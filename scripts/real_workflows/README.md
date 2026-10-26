# Real repository save/status/recovery rehearsal (Linux)

This Python 3 driver, using the existing `/usr/bin/time` GNU time executable, qualifies real committed Git trees with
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
wall nanoseconds, child exit, timeout, user/system seconds and block I/O counters.
Protocol v2 launches the command through the existing native GNU `time` at
`/usr/bin/time`, after exec has replaced the large Python parent. The supervisor's
resolved path, SHA256, byte size and complete `--version` output are retained in
`rss-supervisor.json`, protocol, command and receipt metadata; its hash is checked
before and after every invocation. A missing/non-GNU supervisor refuses. This
host's version string may say `UNKNOWN`; the observed binary hash still binds it.
`LC_ALL=C` and an explicit output format make its separately retained `.time`
report parseable. A bounded parser checks the marker, exit and signal diagnostic.
The report hash binds each completed inner measurement.

`rss_measurement.peak_rss_kib` records GNU time's inner child high-water RSS in KiB,
independent of the Python parent's current size. It still has a small native
supervisor/cwd-shell launcher floor and can include the maximum from waited
descendants. It is neither aggregate concurrent process-tree memory nor a perfect
exec-only allocation measurement. No baseline subtraction is applied. On timeout
the killed supervisor cannot finish its report: the inner measurement is explicitly
unavailable (`null`), never silently replaced by the outer counter. Child signal
exits retain negative signal numbers; `outer_exit_code` separately records the
supervisor's exit status. Ordinary nonzero child exits remain available for audit.

The legacy `peak_rss_kib` field continues to record the **raw outer** Linux `wait4`
`ru_maxrss`. It includes inherited pre-exec Python memory and is unqualified for CLI
memory. The dedicated `wait4` avoids cumulative earlier-child maxima but cannot
remove that inherited floor. Existing protocol-v1 receipts are read with this
explicit limitation; a new inner counter cannot retrospectively qualify old runs.

Timings include supervisor/command launch and output writes, exclude inventory
comparisons, supervisor hashing and receipt I/O, and do not separate hashing, CAS
or publication. CPU/block counters remain the raw outer supervisor/child counters;
block counters are kernel accounting units, not application byte counts.

The process group, including the supervisor and owned descendants, is killed and
the direct supervisor child reaped on timeout/interruption. The runner does not
become a global subreaper: killed orphan descendants are adopted by the existing
host reaper. The focused control uses its own isolated subreaper to prove the
owned grandchild was killed and to reap it without changing the caller.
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
samples, median/range, legacy raw outer wait4 RSS with explicit inheritance metadata,
and, for protocol v2, separate inner child RSS samples/maximum/scope with validated
supervisor provenance and raw report hashes,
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

Focused process controls retain evidence under `TMPDIR` (or `/tmp`) and include
an inflated 64 MiB parent, a known 96 MiB allocating child, nonzero/signal exits,
and an isolated timeout/owned-grandchild kill/reap control. The optional immutable
CLI pair enables the tiny three-round real save/status/recovery smoke only:

```sh
python3 scripts/real_workflows/test_rehearse.py
CKPT_REAL_BIN=/absolute/immutable/ckpt RECOVER_REAL_BIN=/absolute/immutable/checkpoint-recover REAL_SOURCE_SHA=FULL_SOURCE_SHA python3 scripts/real_workflows/test_rehearse.py
```

These controls qualify the accounting mechanism. They do not supply new resource
measurements for the historically retained corpora; those require fresh serial runs.
