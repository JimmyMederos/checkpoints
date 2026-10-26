# Real repository save/status/recovery rehearsal (Linux)

This dependency-free Python 3 driver qualifies real committed Git trees with
ordinary `ckpt save`, `ckpt ws status`, and standalone `checkpoint-recover`.
It never checks out or edits originals, runs repository code, installs dependencies,
changes privileges, evicts caches, or removes evidence. Run from a trusted checkout
with existing release binaries; the output parent must already exist.

First review the manifest (the example records observed local commits, not a
promise those repositories will always be present). Freeze only the repositories
you intend to measure:

```sh
python3 scripts/real_workflows/rehearse.py --parent /path/on/a/local/disk freeze --manifest scripts/real_workflows/local-corpus.example.json
```

The printed exclusive `real-workflow-freeze-*` directory contains raw Git blob
exports and independently hashed inventories. It uses `ls-tree` and streaming
`cat-file`, bypassing checkout filters, export-ignore, export-subst, dirty working
files, untracked originals, generated dependencies, and hardlinks. No remote is
contacted. Commit IDs must be complete. By default gitlinks/submodules, non-UTF-8 paths or
link targets, special modes, unsafe paths and fixture-name collisions refuse;
a failed export remains available. Only ordinary 0644/0755 Git modes are exported.
`git-tree.json` retains every Git-tree path/mode/object ID, including gitlinks.
For a repository whose gitlinks are deliberately uninitialized, freeze may use
`--allow-uninitialized-gitlinks`. This explicitly exports only the committed blob
tree: no gitlink directory, referenced commit contents or local submodule files
are exported. `gitlink-policy.json` and `export.json` retain every omitted path
and commit ID; that declaration follows the corpus into run `protocol.json`.
Label results "committed blob tree with uninitialized gitlinks", never complete
repository/submodule recovery. The option neither fetches submodules nor depends
on `.gitmodules`. Default refusal also retains the complete Git-tree inventory
and gitlink policy, so unsupported inputs have concrete evidence.
Symlinks retain their target text and are never followed. Frozen bytes are
checked before and after every corpus run. Full trees can be large: review
`export.json` and available disk capacity before the run. Each build and each of
three rounds retains a source, store, three recovered versions, and inventories.

Create a JSON builds file with one or more objects:

```json
[
  {
    "name": "candidate",
    "ckpt": "/absolute/immutable/release/ckpt",
    "recover": "/absolute/immutable/release/checkpoint-recover",
    "source_sha": "FULL_40_OR_64_HEX_SOURCE_SHA",
    "profile": "release",
    "compiler": "record exact rustc -Vv output or retained log path",
    "build_log": "/absolute/retained/build.log",
    "source_dirty": false
  }
]
```

```sh
python3 scripts/real_workflows/rehearse.py --parent /path/on/a/local/disk --timeout 300 run --corpus /absolute/real-workflow-freeze-UNIQUE --builds /absolute/builds.json
```

The driver observes SHA256 and size of both executable files before and after.
Source SHA, profile, compiler, build log and cleanliness are operator-supplied
build provenance; hashes cannot prove a binary was built from that source.
Keep the actual build logs. The driver hashes itself, captures host/load/filesystem
probes and removes `CHECKPOINT_*`, `CKPT_*`, and inherited `GIT_*` environment
variables from children. It disables global/system Git configuration and optional
Git index writes. Other environment variables are inherited; record external
instrumentation separately.

Each round copies the frozen tree with real file copies and preserved symlinks,
then creates a fresh local Git repository and baseline commit with hooks disabled.
Before `git add` or `git commit`, local configuration disables automatic GC and
maintenance, including detached modes. A bounded foreground
`git gc --no-detach --prune=never` finishes packing the owned baseline before its
Git metadata witness is taken. This prevents delayed automatic GC from racing
the preservation check; packing is setup, not ordinary save/status timing.
This local repository supports meaningful tracked/untracked status; it is **not
an original Git history backup**. No original hooks, config, index or object store
are copied. The driver independently verifies local Git metadata preservation
across Checkpoints commands. Original Git backup remains a separate responsibility;
recovery here promises selected working files only.

Selection is explicitly controlled, **not a test of each repository's default
policy**. The original `.ckptignore` and its hash remain in the frozen inventory.
Only the owned round's root policy becomes one anchored exclusion:
`/real-workflow-ignored/`. All otherwise eligible files are selected, including
tracked code and deliberately untracked notes. The independent inventory oracle
excludes `.git`, `.jj`, `.sl` segments, the root `.checkpoint-workspace`, and that
one ignored fixture directory. Stores are outside the source tree. Directory
modes, empty directories, ACLs and xattrs are outside the comparison. Ordinary
file modes, exact paths, streamed SHA256 byte digests, entry type, and symlink
targets are compared; no recovery-side links are followed.

Each of three fresh rounds measures initialization, initial save, clean status,
no-change save, clean status, then a one-byte edit in a real tracked source file
with identical length and exact restored mtime. Status must count one modified
path; save must publish a different checkpoint and status must become saved.
Then another tracked file is deleted and an untracked note added. Status must
count exactly one addition and removal; save and clean status follow. Every CLI
invocation is a fresh process. Recovery of all three historical checkpoints
happens after these edits, into distinct paths that do not exist. Independent
inventories and receipt file/link counts must agree. Source and local Git
metadata must remain unchanged by recovery. The notes include mode 0640, an
executable and a symlink; ignored scratch content must be absent in recovery.

`commands.jsonl` and per-command raw stdout/stderr/argv/receipt files retain
wall nanoseconds, exit, timeout, user/system seconds, Linux wait4 peak child RSS
in KiB and block I/O operation counters. `posix_spawn` plus a dedicated `wait4`
collects each child's usage, avoiding cumulative `RUSAGE_CHILDREN` maxima.
**The raw `ru_maxrss` counter includes inherited pre-exec Python memory. It does
not isolate CLI memory usage after exec.** A control with the same tiny target
and a larger measurement parent reproduced this floor; constant phase values
must not be read as equal application memory requirements. The counter can also
include the maximum from waited descendants; it is not total concurrent
process-tree memory. Keep existing raw values for auditability, without baseline
subtraction or a claim about CLI allocation/peak bounds. A future RSS protocol
needs a small post-exec supervisor and fresh qualification; these runs have not
measured that quantity. Timings include
process launch and output writes, exclude inventory comparisons and receipt I/O,
and do not separate hashing, CAS or publication. Block counters are kernel
accounting units, not bytes read or written by the application.

The process group is killed and the direct child reaped on timeout/interruption.
Exports also have a bounded alarm and kill/reap path. There are no performance
thresholds. Warm caches and setup/readback affect results; no cold-cache or
isolated-host claim follows. Build order alternates each round; three rounds are
odd, so first position is not balanced. Compare like profiles and disclose host
load, corpus selection, all samples and retained failures. Review commands by
`context`/`label`; initial save, no-change save, changed saves and recoveries have
separate command rows. Summaries must not pool them as one verb.

A run writes `SUCCESS` only when all comparisons pass. `FAILED.txt`, partial
sources/stores/recoveries, logs and comparisons remain on failure. There is no
cleanup command. Inspect owned evidence before any separate manual cleanup;
never recursively remove the input repositories or the results parent.

Summarize a completed run without pooling different phases:

```sh
python3 scripts/real_workflows/summarize.py /absolute/real-workflow-run-UNIQUE > summary.json
```

The summarizer requires `SUCCESS`, no failure marker, successful comparisons,
and exactly three distinct rounds for every corpus/build/phase. It reports all
samples, median/range, raw wait4 RSS with explicit pre-exec-inheritance metadata,
CPU and block counters, and retained source
and store sizes. Recorded `protocol.json` corpus extraction is authoritative;
the summary does not read an external freeze directory, so moving or changing
that directory cannot relabel measured commits or gitlink omissions. Corpus and
build names must be unique; source commits, binary hash/size declarations,
finite nonnegative counters, all recovered-version size inventories and exact
comparison outcomes are validated. Source SHA/profile remain operator build
declarations; the summary copies binary observations without rebuilding or
rehashing executable paths. Three samples do not establish tail latency.

Summary-only negative controls perform no Git or CLI workload:

```sh
python3 scripts/real_workflows/test_summarize.py
```
