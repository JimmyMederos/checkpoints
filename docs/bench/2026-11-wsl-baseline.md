# `ckpt ws new` vs `git worktree add`: WSL2 baseline, 2026-11

A reference point for later speed changes, measured with
[`scripts/bench-ws-new.sh`](../../scripts/bench-ws-new.sh) (see
[PERFORMANCE.md](../PERFORMANCE.md)). All times are milliseconds of wall
time. "Ready" means the make plus the first `git status --porcelain` in the
new tree. Medians exclude the untimed warm-up round.

## Machine and environment

- Host: Windows 11, AMD Ryzen 7 9850X3D (8 cores, 16 threads).
- WSL2, Ubuntu 26.04, kernel `6.18.33.2-microsoft-standard-WSL2`. The
  `.wslconfig` caps memory at 8 GB with 8 GB swap and
  `autoMemoryReclaim=dropCache`. Linux sees 16 CPUs and 7.9 GB RAM.
- Filesystem: ext4 on the WSL virtual disk (`/dev/sdd`,
  `rw,relatime,discard,data=ordered`). The scratch, corpora and stores are
  all on it.
- git 2.53.0, GNU cp 9.7.
- `ckpt`: release build of `main` at `8e788ac`, rustc 1.98.1, sha256
  `8b299b506820e991abf301fc34ec958c03e7e8166a19703332f50f32cb61ab28`.
- Quiet-machine protocol: each timed batch held an exclusive `flock` on a
  lock file that another agent's cargo builds take shared, so no build ran
  during a batch. Load average sat between 2 and 5 during the kernel
  batches, mostly the benchmark's own IO wait, and about 1.4 for cargo. The
  Windows host was not otherwise controlled.

## Corpora

| corpus | rev | files | incremental base (`<rev>~20`) | base differs in |
|---|---|---:|---|---:|
| Linux kernel | `f93eb7cfc4bf` (Merge tag 'efi-fixes-for-v7.4-1') | 97,387 | `1f1b6ca3145a` | 342 files |
| rust-lang/cargo | `dbaabd2d3c04` (fix(fix): check VCS status with gitoxide) | 3,102 | `9ae79c984e55` | 188 files |

Both corpora were cloned from GitHub with `--depth 60`.

## Results

Arms, in brief:

- `git`: `git worktree add -b`.
- `cp-a`: `cp -a` of an extracted tree of the same commit. It has no status
  step. It is a one-thread copy, not a lower bound: ckpt writes with several
  threads and beats it on the kernel.
- `cold`: a fresh store, so the import of the tree is included.
- `warm`: the tree is already imported.
- `incremental`: the store holds `<rev>~20`, so only the changed blobs are
  imported.
- Synced rows include ckpt's tree barrier. `--no-sync` rows omit the barrier
  but still journal metadata durably. git does not fsync.

### Linux kernel (97k files), 7 rounds per batch

| arm | batch 1 ready median (min–max) | batch 2 ready median (min–max) | batch 1 make / status |
|---|---:|---:|---:|
| git | 9297 (8344–10256) | 9290 (8559–14445) | 9116 / 178 |
| cp-a | 11775 (6437–23973) | 14492 (7059–29248) | 11775 / – |
| ckpt cold | 10291 (8963–32632) | 16370 (8206–33518) | 10137 / 154 |
| ckpt cold `--no-sync` | 8395 (7758–16107) | 11486 (7919–36882) | 8180 / 193 |
| ckpt warm | 6071 (5731–12142) | 11350 (6185–25109) | 5889 / 151 |
| ckpt warm `--no-sync` | 4854 (4577–7719) | 5036 (4596–34803) | 4695 / 188 |
| ckpt incremental | 7756 (7591–9305) | 13152 (7952–33129) | 7612 / 153 |
| ckpt incremental `--no-sync` | 6929 (6594–11103) | 12468 (6747–30174) | 6736 / 193 |

The batches are separate runs and are not pooled. Two medians repeat across
batches: git (9.30 s, then 9.29 s) and warm `--no-sync` (4.85 s, then
5.04 s). The other arms do not. In batch 2, rounds 1–3 were slow for every
write-heavy arm, `cp -a` included (up to 29 s), and rounds 4–7 returned to
batch-1 levels. Batch 1 is the quieter of the two. The batch-2 medians show
how far this setup can move. Treat a kernel difference smaller than that
spread as unresolved, unless git and warm `--no-sync` in the same batch also
match these values.

### rust-lang/cargo (3.1k files), 21 rounds

| arm | ready median | min–max | IQR | make median | status median |
|---|---:|---:|---:|---:|---:|
| git | 752 | 706–869 | 733–761 | 693 | 60 |
| cp-a | 698 | 675–893 | 695–719 | 698 | – |
| ckpt cold | 949 | 830–3037 | 858–1187 | 925 | 24 |
| ckpt cold `--no-sync` | 863 | 775–1262 | 803–967 | 833 | 25 |
| ckpt warm | 880 | 763–2857 | 806–1025 | 854 | 24 |
| ckpt warm `--no-sync` | 810 | 731–1195 | 745–893 | 780 | 24 |
| ckpt incremental | 930 | 831–1352 | 868–1020 | 899 | 24 |
| ckpt incremental `--no-sync` | 864 | 774–1299 | 831–954 | 839 | 24 |

A provisional run before the 8 GB cap (same binary, 21 rounds) gave medians
within 3% of these.

## Where ckpt's time goes

These are medians of ckpt's own `ws new --json` `elapsed_ms` steps. The
`git` step wraps the file write and the registration with git, so `git −
write` is the registration alone. `write − write.files` is the tree barrier
when synced, and only a few milliseconds with `--no-sync`. Steps overlap
(the intent record is written beside the files), so columns do not add up
to `total`.

| corpus | arm | plan | import | write.files | barrier (write − write.files) | registration (git − write) | record | total |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| kernel (batch 1) | cold | 326 | 2837 | 4808 | 2154 | 222 | 7 | 10096 |
| | cold `--no-sync` | 391 | 3121 | 3645 | 151 | 387 | 21 | 8146 |
| | warm | 349 | 0 | 3761 | 1512 | 227 | 7 | 5862 |
| | warm `--no-sync` | 338 | 0 | 3698 | 195 | 420 | 18 | 4664 |
| | incremental | 393 | 1853 | 3816 | 1239 | 202 | 7 | 7553 |
| | incremental `--no-sync` | 381 | 1979 | 3766 | 145 | 397 | 28 | 6680 |
| cargo | cold | 24 | 57 | 611 | 149 | 71 | 7 | 915 |
| | cold `--no-sync` | 28 | 59 | 591 | 5 | 89 | 7 | 823 |
| | warm | 23 | 0 | 589 | 143 | 71 | 7 | 847 |
| | warm `--no-sync` | 28 | 0 | 588 | 6 | 92 | 7 | 773 |
| | incremental | 23 | 46 | 584 | 140 | 70 | 7 | 889 |
| | incremental `--no-sync` | 28 | 50 | 593 | 6 | 103 | 7 | 829 |

The derived columns are differences of medians. Batch 2 has the same shape,
with its excess in `write.files`, the barrier and the registration.

- **Kernel.** Writing the files (about 3.7 s) is faster than git's whole
  checkout (9.1 s), so warm `--no-sync` is ready in about half git's time.
  The cold synced arm is the one that loses to git. It adds the import
  (2.8 s) and the tree barrier (2.2 s) to the write. Incremental cuts the
  import to 1.9 s.
- **Cargo.** Every ckpt arm is slower than git, by 8% (warm `--no-sync`,
  +58 ms) up to 26% (cold synced, +197 ms). The file write (about 590 ms) is
  again faster than git's make (693 ms). The fixed costs eat that margin:
  plan (about 25 ms), import (about 50 ms cold), registration (70–100 ms)
  and, when synced, the barrier (about 145 ms).
- **Registration under `--no-sync`.** It costs more than when synced (about
  400 ms against 220 ms on the kernel), and it is where the `--no-sync`
  stalls land. A likely cause: with `data=ordered`, the first journal fsync
  after the files flushes their pending data, a cost the synced arm already
  paid in its barrier.

## Syscalls and fsyncs (kernel, one warm `ws new`, `strace -f -c`)

| | git worktree add | ckpt `--no-sync` | ckpt synced |
|---|---:|---:|---:|
| total syscalls | 686,587 | 942,730 | 942,955 |
| `fsync` | 0 | 61 | 63 |
| `syncfs` | 0 | 0 | 1 |
| `openat` / `write` | 201k / 172k | 104k / 195k | 104k / 195k |
| `fchmod` / `utimensat` per file | 0 / 0 | 97k / 97k | 97k / 97k |
| `pread64` | 0 | 107k | 107k |
| `wait4` / `clock_nanosleep` | 2 / 0 | 1,221 / 1,201 | 1,252 / 1,232 |

The synced tree barrier is one `syncfs`, not an fsync per file. The fsync
count does not grow with the size of the tree. ckpt's extra calls per file
are the mode and mtime it sets (`fchmod`, `utimensat`) and the read of the
stored blob (`pread64`). git writes and `fstat`s each file instead. The
roughly 1,200 paired `wait4` and `clock_nanosleep` calls look like a polling
wait on child processes. These counts are under strace, so its times are not
comparable to the timed rows.

## What this does and does not show

It shows end-to-end, warm-cache latency of one machine's WSL2 ext4 virtual
disk, for one kernel and one mid-size Rust commit, with the binary and
protocol pinned. That is enough to compare a later branch on the same setup
(see below). It is not bare metal. The virtual disk, Hyper-V and the Windows
host's own IO sit under every write. A `cp -a` costs about 0.07–0.2 ms per
file here.

**Was "warm" really warm?**

- Cargo: yes. Its working set is a few hundred MB. `Cached` grew through the
  batch (2.98 → 3.09 GB), git's status time and the first measured round
  show no drift, and the provisional run before the cap agrees to within 3%.
- Kernel: only approximately. Under the 8 GB cap the working set (the
  clone's objects, the store, the extracted reference tree and the trees
  being written) is a large part of RAM. The kernel reclaimed page cache
  during the runs: `pgsteal_kswapd` was about 17M pages since boot and about
  310 MB was swapped out. `Cached` rose from 3.8 to 5.9 GB in batch 1 and
  fell from 5.9 to 4.1 GB in batch 2. Memory pressure stayed low (avg300 at
  most 0.22%), so this was background reclaim rather than thrashing. Some
  reads in the kernel runs, more of them in batch 2, likely missed the cache.
- `autoMemoryReclaim=dropCache` drops caches on an idle VM. The counter
  `drop_pagecache` stayed 0, so no explicit drop happened during these runs.
  An idle gap before a batch can still start it colder than the warm-up
  round assumes.

**The rest of the noise is on the write side.** Single samples stall by
0.5–2 s on cargo and 5–25 s on the kernel. ckpt's stalls land in its tree
barrier (synced) or in the registration (`--no-sync`). `cp -a` stalls just
as badly. IO pressure (avg300) was 6.7% after kernel batch 1 and 18% after
batch 2. Batch 2 started right after the other agent's `cargo test`
released the lock, with load at 4.4. The disk is mounted with `discard`, so
deleting each round's tree also issues discards; whether that contributes is
untested.

Use medians and IQRs. Run the kernel at least twice and compare each batch's
git and warm `--no-sync` rows to the anchors above before reading the
others. Seven kernel rounds cannot resolve changes smaller than tens of
percent in the write-heavy arms. Cargo, at 21 rounds, resolves about 5–10%.

## Raw samples and re-running

Raw samples are kept outside the repository, in WSL under
`/home/jimmy/bench/runs/`:

- kernel: `ckpt-bench-wsnew.PpIMnE` (batch 1, with strace) and
  `ckpt-bench-wsnew.ixok3U` (batch 2);
- cargo: `ckpt-bench-wsnew.WGAAZp`;
- provisional runs from before the cap: `ckpt-bench-wsnew.sd4iha` (cargo)
  and `ckpt-bench-wsnew.OGGFLa` (kernel, stopped after 30 samples).

Each holds `metadata.txt`, `samples.tsv`, `stages.tsv`, `summary.txt`, the
logs and the `strace-*.txt` files. The cargo run and the first kernel batch
used a driver that differs from the committed one only in the `cp-a`
comment.

To measure another branch against this baseline, build it to a fixed path
and run under the same lock:

```sh
BENCH_DIR=~/bench/runs BENCH_BIN=/path/to/branch/ckpt BENCH_LABEL='<branch> <sha> release' \
  flock -x ~/bench/.quiet.lock scripts/bench-ws-new.sh ~/bench/corpora/linux 7 f93eb7cfc4bfa5d46340f360873726e3e77f2365
BENCH_DIR=~/bench/runs BENCH_BIN=/path/to/branch/ckpt BENCH_LABEL='<branch> <sha> release' \
  flock -x ~/bench/.quiet.lock scripts/bench-ws-new.sh ~/bench/corpora/cargo 21 dbaabd2d3c045323c87087dcb31f05bdef67aaad
```

Add `BENCH_STRACE=1` for the syscall counts. Run the kernel at least twice.
