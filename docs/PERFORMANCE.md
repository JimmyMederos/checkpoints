# Repeatable CLI performance comparisons

`scripts/perf/main.rs` is a portable, dependency-free Rust driver for comparing
two already-built `ckpt` binaries on Linux and Windows. It adapts the paired
application driver used to qualify the content SHA-256 backend. It measures
warm, unchanged `save --json` and clean `diff --json` wall-clock latency. It is
separate from `scripts/bench.sh`, which copies a supplied tree and measures
additional operations using Bash.

`scripts/bench-materialize.sh <git repo> [runs]` compares writing a checkpoint
out as a new directory (`ckpt materialize`, synced and `--no-sync`) with `git
worktree add` and `git clone --local --no-checkout` + `checkout` of the same
tree, on the filesystem `BENCH_DIR` names; `BENCH_RESTORE_FILES=1` adds the
older `restore-files --root <empty dir>`. It reports the median and minimum of
`runs` warm rounds (default 7) and files/s; `sync` runs before every timed
command, so a synced variant pays only for its own writes.

`scripts/bench-ws-new.sh <git repo> [runs] [rev]` compares a ready agent
workspace: `git worktree add -b` (and `git -c checkout.workers=0 worktree
add`, Git's fastest plain checkout, one worker per core) then the first
`git status --porcelain`, against `ckpt ws new` (cold: into a fresh store, the import of the commit's
tree included; warm: the tree already imported) then the same `git status`,
each synced and `--no-sync`, under `nice`, with HOME in the scratch directory
for both tools. It fails a run whose tree is not clean or that did not take
the fast path, and reports make, status and ready medians and the ready
minimum and maximum. A `cp -a` arm copies an extracted tree of the same commit
(no status): a one-thread copy reference for the filesystem, not a lower bound. ckpt runs with `--json`, so each
run's `elapsed_ms` steps are kept in `stages.tsv` and summarized by median.
`BENCH_STRACE=1` adds `strace -f -c` counts of one warm `ws new` (`--no-sync`
and synced) and one `git worktree add`. `BENCH_VARIANTS` runs a subset (for a
large tree, say `"git-parallel ckpt-cold-no-sync ckpt-warm-no-sync"`), and
`BENCH_CLONE=shared` clones with `git clone --shared` to measure a repository
that borrows its objects through `objects/info/alternates`. Results from one machine are in
[bench/](bench/).

`scripts/bench-ws-recycle.sh <git repo> <old rev> <new rev>` measures the
time to a BUILT workspace: a fresh `ws new` of `<new rev>` plus a build,
against `ws new --recycle` of a released tree built at `<old rev>` plus a
build, with the build output inside the tree (`target/`) and, separately,
outside it keyed by the tree's path. It prints the load average around each
step, the recycle's own step times, and checks the recycled tree is clean
at the new commit. `BENCH_SYNC=0` adds `--no-sync` to both; `BENCH_BUILD`
replaces the build (`true` measures the checkout alone).

There are no timing thresholds or performance pass/fail gates. Shared runners
are suitable for correctness smoke tests, but their timing noise must be
reported when interpreting results.

## Build and run

Run from a checkout with the repository's pinned Rust toolchain. Build each CLI
in its own target directory and retain its build log, exact source revision,
compiler (`rustc -Vv`), profile, flags and whether the source was dirty. Never
overwrite a binary during a comparison. `release` and `dist` are different
profiles: compare like with like unless that is the question being measured.

Linux, with two existing binaries (the parent directory must already exist):

```sh
WORK=/path/on/a/local/disk   # outside the repository; results land here
mkdir -p "$WORK/perf-harness-target" "$WORK/perf-results"
rustc --edition=2021 -O -D warnings scripts/perf/main.rs -o "$WORK/perf-harness-target/perf-harness"
"$WORK/perf-harness-target/perf-harness" "$WORK/perf-results" /absolute/baseline/ckpt /absolute/candidate/ckpt 'BASE_SHA release rustc-1.98.1 clean' 'CANDIDATE_SHA release rustc-1.98.1 clean' 8
```

The labels are free-form **operator-supplied provenance**, not verified claims.
Replace the example binary paths and SHA labels with the builds being tested.
To build a CLI, for example:

```sh
CARGO_TARGET_DIR="$WORK/perf-harness-target" cargo build --locked --release -p checkpoint-cli -j2
```

For a runnable same-binary correctness check with tiny fixtures:

```sh
"$WORK/perf-harness-target/perf-harness" "$WORK/perf-results" "$WORK/perf-harness-target/release/ckpt" "$WORK/perf-harness-target/release/ckpt" 'same binary control' 'same binary control' 2 --smoke
```

Windows PowerShell, keeping build and fixture output on E: (create only these
dedicated output directories if absent):

```powershell
New-Item -ItemType Directory -Force E:\ckpt-perf-target, E:\ckpt-perf-results
$env:CARGO_TARGET_DIR = 'E:\ckpt-perf-target'
cargo build --locked --release -p checkpoint-cli -j2
rustc --edition=2021 -O -D warnings scripts/perf/main.rs -o E:\ckpt-perf-target\perf-harness.exe
E:\ckpt-perf-target\perf-harness.exe E:\ckpt-perf-results E:\ckpt-perf-target\release\ckpt.exe E:\ckpt-perf-target\release\ckpt.exe 'same binary control' 'same binary control' 2 --smoke
```

For a Windows comparison, substitute two separately built binary paths, their
build labels, and `8` rounds; omit `--smoke`. If running through Bash on Windows,
use `C:\Program Files\Git\bin\bash.exe`, not the WSL launcher.

The driver requires `sha256sum` on Linux or the built-in `certutil.exe` on
Windows. It hashes both binaries before and after the comparison, records
their paths and sizes, and fails if either fingerprint changes. These checks
identify the observed files; they cannot detect a transient replacement that
was changed back. Use stable, trusted binary paths. It also hashes the driver
itself. Host compiler, CPU, OS, filesystem and capacity probes retain their raw
command output and status. A failed optional host probe is recorded as such;
it does not become an invented hardware value. Host `rustc -Vv` does not prove
which compiler built either supplied binary.
Linux also records raw `/proc/loadavg` before and after the workload; those
snapshots describe shared-host contention, not an isolated performance model.

## Workloads and protocol

| Case | Files | Bytes per file | Total source bytes |
| --- | ---: | ---: | ---: |
| `1000smallfiles` | 1,000 | 4,096 | 4,096,000 |
| `64mediumfiles` | 64 | 2,097,152 | 134,217,728 |
| `1largefile` | 1 | 134,217,728 | 134,217,728 |

Fixture algorithm version 1 has no random seed: each file is filled with ASCII
`A`, then its first eight bytes become its zero-based index as a little-endian
`u64`. Names are `file-0000.bin`, etc. Files have distinct contents. These are
flat synthetic binary files, not a representative repository, compression
corpus, directory-depth workload or ignore-pattern benchmark. `--smoke` keeps
the three case names but reduces each to at most four files of 64 bytes;
metadata explicitly identifies that mode and the actual sizes.

For each case, the driver creates one source root and two separate stores.
Each binary initializes and first saves its own store, then warms `save` and
`diff` once without recording those times. Both binaries read the same source
files and filesystem; they do not share writable stores. Each measured round
runs baseline save/diff then candidate save/diff, alternating the first binary
on the next round. An even number of rounds (2–1,000; default 8) balances first
position. Cases always run in the table's order. A save always precedes its
binary's diff, so the latter may benefit from those reads. No cache eviction
is attempted; “warm” describes this protocol, not a measured cache-residency
guarantee. Setup, generation and correctness checks also warm caches.

Every command must exit successfully. Every measured save must report
`unchanged: true`, and every measured diff must report zero differing files.
These are narrow, indentation-sensitive checks against `ckpt`'s pretty JSON
contract, not a general JSON parser. Missing, duplicate, wrong or reformatted
scalar fields fail the run and name the raw log. After measurements, an
untimed check changes the last byte of `file-0000.bin` from `A` to `B`, preserving
file length and restoring its exact original modification timestamp. Both
binaries must then report one differing file, capture the edit, and report a
clean diff. Each runs `prove --no-tree --keep --into` into a freshly created
empty output. The driver independently checks every materialized file against
the generator, checks entry counts and rejects links/reparse points. It also
checks source bytes before/after timing. This detects completed edits and
incorrect byte capture on these fixtures; it is not a concurrency or hostile
filesystem proof.

Child `CHECKPOINT_*` and `CKPT_*` variables are removed so crash/pause hooks,
test budgets, ENV keys and lock overrides cannot silently change the workload.
Other environment variables are inherited. Do not run with special filesystem
interposition or unrelated instrumentation unless explicitly recording it.

## Results, retention and limits

The driver prints the exact unique `ckpt-perf-...` child created under the
existing parent, then retains everything on success or failure. It exclusively
creates the child and its files, never adopts or clears an existing run, never
reads a user-supplied source tree, and contains no recursive cleanup operation.
Use a trusted parent on the filesystem being studied; keep other processes
from changing run files. Linux run directories are created with mode 0700.
This benchmark is not a security boundary against a hostile same-user process.

Expect roughly 1.6 GiB of retained data per full run (source, both stores,
changed-file objects and both readbacks), plus logs and filesystem overhead.
Allow additional room for CLI build outputs. Fixture verification can hold
about 256 MiB of file/expected bytes in the driver, in addition to the CLI's
memory. Smoke runs retain small fixtures but still keep command logs.

The owned paths are precisely the printed run directory and its children:
`metadata.txt`, `samples.tsv`, `pairs.tsv`, `summary.tsv`, `logs/`, and each
case's `source/`, `baseline-store/`, `candidate-store/`, `readback-0/` and
`readback-1/`. `SUCCESS` is written only after all checks. A failed run has
`FAILED.txt` when writable and must never be pooled as a completed comparison;
partial samples and exact per-command diagnostics remain available. Each log
prefix has command, stdout, stderr and status files (spawn failures have the
command and failure status). No fixture cleanup occurs even on failure.

Retention is deliberate: there is no generic cleanup command. Before manually
removing an exact owned run, inspect it for unexpected links, Windows junctions
and other reparse points, and mounted directories; ownership of the original
run is not proof that its current descendants are safe to traverse. Preserve
logs and failure fixtures needed for diagnosis. Do not recursively delete the
results parent or an arbitrary input path.

`samples.tsv` records nanoseconds, case, verb, binary index (0 baseline,
1 candidate), round, position and the command-log prefix. `summary.tsv` gives
all-sample minimum, median and maximum in milliseconds; for even sample counts,
the median averages the two central values. `pairs.tsv` retains per-round
candidate/baseline ratios as well as both durations. Ratios below 1 mean lower
candidate latency for that pair; ranges or ratios alone are not significance
tests. Retain separate repeated runs and disclose CPU, filesystem, host load,
compiler/profile, case sizes, cache protocol and sample counts with any claim.
Do not pool different modes, build profiles or fixture configurations.

Timing includes child process startup and output collection, excluding log I/O
and the driver's validation. These are end-to-end measurements. Neither
`save - diff` nor a ratio isolates hashing, reads, CAS verification or
publication. Cold saves and publication cost are not separately measured.
Separating those costs requires a profiler or a separately reviewed minimal
instrumentation design around genuinely isolated stages; this harness changes
no production code. No universal speedup or cold-cache claim follows from it.

## Correctness checks

Capture's read-ahead memory accounting reserves buffer capacity from each
fresh file-handle observation before allocation. Walk-time sizes only steer
the item window; they do not authorize memory. Completed results and the file
being published stay charged until the sink callback returns. A retry drops
its old buffer before releasing the charge and allocating a new observation;
buffers do not grow geometrically during a read. Growth beyond an observation
is detected without appending the extra chunk, then uses the existing bounded
stability retry policy.

The shared read-ahead budget is 128 MiB. Only the oldest unconsumed file can
use a progress allowance of up to `CaptureRequest.max_file_bytes` (256 MiB by
default), so the aggregate capture-buffer capacity is bounded by their sum:
384 MiB with shipped defaults. This allowance prevents deadlock when a file
grows while younger results already occupy the shared budget, and permits a
file larger than 128 MiB without silently admitting other oversized buffers.
The worker count remains capped at 16, with 64 KiB of read scratch per active
worker; the 1024-item window remains separate. This is a buffer-capacity bound,
not a process RSS bound: allocator overhead, stacks, walk/manifest/cache
metadata, and memory retained or copied by a sink are additional. Zero- and
one-worker requests use the same accounting. These bounds do not establish an
atomic snapshot or deletion safety under concurrent mutation.

The CLI integration test imports the same driver and compares the real binary
to itself on smoke fixtures. Unit tests cover deterministic contents,
same-length/timestamp-preserving edits, exclusive creation, scalar failures,
median calculation, incomplete samples, refused links, failed child status and
preserved diagnostic paths. Tests impose no timing threshold.

```sh
CARGO_TARGET_DIR="$WORK/perf-harness-target" cargo test --locked -p checkpoint-cli --test perf_harness -j2 -- --nocapture
rustc --edition=2021 --test -D warnings scripts/perf/main.rs -o "$WORK/perf-harness-target/perf-harness-tests"
"$WORK/perf-harness-target/perf-harness-tests"
```

Use equivalent E: output paths on Windows. Its symlink unit test requires
Developer Mode or symlink privilege, matching the repository test requirement.
