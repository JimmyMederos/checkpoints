#!/usr/bin/env bash
# A ready agent workspace: `ckpt ws new` against `git worktree add`.
#
#   scripts/bench-ws-new.sh <git repo> [runs] [rev]
#
# Makes a private clone of the repository (so both tools work on the same
# objects), a ckpt store in it, then times `runs` rounds (default 7, after
# one untimed warm-up round) of each variant, each into a new directory on
# the same filesystem. "ready" is the time until `git status --porcelain`
# has answered in the new tree (the first status after a checkout is the
# one that pays for any file git cannot trust by its stat):
#
#   git              git worktree add -b <branch> <dir> <rev>; git status
#   git-parallel     git -c checkout.workers=0 worktree add ... (one checkout
#                    worker per CPU: Git's fastest plain checkout); git status
#   ckpt-cold        ckpt ws new <name> --rev <rev> into a brand-new store
#                    (the import of the commit's tree is included); git status
#   ckpt-warm        ckpt ws new <name> --rev <rev>, tree already imported;
#                    git status
#   ckpt-incremental ckpt ws new <name> --rev <rev> into a store that holds
#                    an import of an older commit only (BENCH_OLD_REV, default
#                    <rev>~20): the fleet case, where most blobs are stored
#                    and only the changed ones are imported; git status
#   cp-a             cp -a of the commit's files, extracted once (untimed);
#                    no status (a copy has no git metadata): a one-thread
#                    copy reference for this filesystem, not a lower bound
#
# ckpt runs with --json; each run's `elapsed_ms` steps go to stages.tsv and
# their medians to summary.txt. metadata.txt records kernel, CPU, memory,
# filesystem, git and cp versions, and uptime and page cache at start and end.
#
# ckpt variants run twice: synced and not. git does not fsync a checkout by
# default (core.fsync). Synced is `--sync` (since 2026-11-28; before it, the
# default); the other passes --no-sync (since then the default, and still
# accepted). Without the tree barrier ckpt still durably journals metadata, so it is not durability-equivalent
# to git. Synced rows include ckpt's tree durability cost. Everything runs under `nice`, with the page cache warm and `sync`
# before each timed command. HOME points into the scratch directory for both
# tools, so neither reads your global git configuration.
#
# With BENCH_STRACE=1 it also retains `strace -f -c` syscall counts of one
# warm `ckpt ws new` --no-sync and one synced, and of one `git worktree add`.
#
# BENCH_VARIANTS (space separated) selects variants, in this order, from
# the full list below; the default runs all of them. BENCH_CLONE=shared clones
# with `git clone --shared` (the clone borrows the source's objects through
# objects/info/alternates, and the source is only read) instead of copying
# every object, to measure repositories that use alternates.
#
# Requires Linux, Bash 4.4+, Git, Python 3 and GNU coreutils (plus strace
# only when BENCH_STRACE=1).
# Environment: BENCH_DIR (where the scratch goes; default $TMPDIR or /tmp:
# use the filesystem you care about), CKPT_PROFILE (default release).
# BENCH_BIN selects an existing binary and skips building. All samples, command
# logs, metadata and fixtures are retained at the printed scratch path, including
# failures. BENCH_OLD_REV selects the incremental baseline. Odd measured rounds
# reverse variant order. Each ckpt case gets an independently reset store and an
# explicit untimed seed (none for cold), so order cannot change import warmth.
set -euo pipefail
shopt -s inherit_errexit

src_repo=${1:?usage: scripts/bench-ws-new.sh <git repo> [runs] [rev]}
runs=${2:-7}
rev=${3:-HEAD}
[[ $runs =~ ^[1-9][0-9]*$ ]] || { echo "runs must be positive" >&2; exit 1; }
repo=$(cd "$(dirname "$0")/.." && pwd)
profile=${CKPT_PROFILE:-release}
if [[ -n ${BENCH_BIN:-} ]]; then
  bin=$(realpath "$BENCH_BIN")
else
  cargo build --quiet --profile "$profile" -p checkpoint-cli --manifest-path "$repo/Cargo.toml"
  bin=$(realpath "${CARGO_TARGET_DIR:-$repo/target}/$profile/ckpt")
fi
[[ -x $bin ]] || { echo "not executable: $bin" >&2; exit 1; }
# Since 2026-11-28 `ws new` syncs a new tree only with --sync; a binary from
# before has no such flag and syncs by default.
synced_flags=()
if "$bin" help ws new 2>/dev/null | grep -q -- '--sync '; then synced_flags=(--sync); fi
scratch=$(mktemp -d "${BENCH_DIR:-${TMPDIR:-/tmp}}/ckpt-bench-wsnew.XXXXXX")
echo "retained benchmark directory: $scratch"
trap 'code=$?; if ((code)); then printf "exit %s\n" "$code" >"$scratch/FAILED"; fi' EXIT
mkdir -p "$scratch/logs" "$scratch/home"
export HOME="$scratch/home"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS
export GIT_AUTHOR_NAME=bench GIT_AUTHOR_EMAIL=bench@example.com
export GIT_COMMITTER_NAME=bench GIT_COMMITTER_EMAIL=bench@example.com
serial=0
# Timing brackets the child and output collection; command/status log bookkeeping
# is outside the interval. date supplies wall time, not a monotonic clock.
# Call directly, never through command substitution, conditionals or pipelines:
# Bash otherwise suppresses errexit inside functions. Every child gets a log.
run() {
  serial=$((serial + 1))
  log="$scratch/logs/$serial"
  printf '%q ' "$@" >"$log.command"
  printf '\n' >>"$log.command"
  local code=0 start end
  start=$(date +%s%N)
  "$@" >"$log.stdout" 2>"$log.stderr" || code=$?
  end=$(date +%s%N)
  elapsed=$(((end - start) / 1000000))
  printf '%s\n' "$code" >"$log.status"
  if ((code)); then
    echo "bench: command failed ($code), see $log.*" >&2
    exit "$code"
  fi
}
timed() {
  run sync
  run nice "$@"
}
sha256sum "$bin" >"$scratch/binary.sha256"
sha256sum "$repo/scripts/bench-ws-new.sh" >"$scratch/driver.sha256"
{
  printf 'binary=%s\nprofile_label=%s\nsource=%s\nruns=%s\n' "$bin" "$profile" "$src_repo" "$runs"
  printf 'build provenance is operator supplied; profile label does not verify prebuilt profile\n'
  printf 'protocol=warm page cache; sync before make; first status; alternating variant order\n'
  printf 'binary_label=%s\n' "${BENCH_LABEL:-unspecified}"
  stat -c 'binary_bytes=%s' "$bin"
  git -C "$repo" rev-parse HEAD
  git -C "$repo" status --porcelain
  date -u
  uname -a
  git --version
  cp --version | head -n 1
  printf 'cpus=%s\n' "$(nproc)"
  grep -m 1 '^model name' /proc/cpuinfo || echo 'model name: unknown'
  grep -E '^(MemTotal|SwapTotal|Cached):' /proc/meminfo
  df -PT "$scratch"
  findmnt -T "$scratch" -o TARGET,SOURCE,FSTYPE,OPTIONS
  printf 'uptime_start=%s\n' "$(uptime)"
} >"$scratch/metadata.txt"
all_variants=(git git-parallel cp-a ckpt-cold-no-sync ckpt-warm-no-sync ckpt-incremental-no-sync ckpt-cold ckpt-warm ckpt-incremental)
read -r -a variants <<<"${BENCH_VARIANTS:-${all_variants[*]}}"
for variant in "${variants[@]}"; do
  [[ " ${all_variants[*]} " == *" $variant "* ]] || { echo "unknown variant: $variant" >&2; exit 1; }
done
printf 'variants=%s\nclone=%s\n' "${variants[*]}" "${BENCH_CLONE:-copy}" >>"$scratch/metadata.txt"
case ${BENCH_CLONE:-copy} in
  copy) run git clone -q --no-local --no-checkout "$src_repo" "$scratch/src" ;;
  shared) run git clone -q --shared --no-checkout "$src_repo" "$scratch/src" ;;
  *) echo "BENCH_CLONE must be copy or shared" >&2; exit 1 ;;
esac
src="$scratch/src"
run git -C "$src" checkout -q --detach "$rev"
commit=$(git -C "$src" rev-parse HEAD)
old_rev=-
if [[ " ${variants[*]} " == *" ckpt-incremental"* ]]; then
  old_rev=$(git -C "$src" rev-parse "${BENCH_OLD_REV:-$commit~20}")
fi
printf 'commit=%s\nold_commit=%s\n' "$commit" "$old_rev" >>"$scratch/metadata.txt"
printf '/.checkpoints/\n/.ckptignore\n' >>"$src/.git/info/exclude"
cd "$src"
# cp-a reference: the commit's files, extracted once (untimed, not registered
# with git), copied by `cp -a` each round.
if [[ " ${variants[*]} " == *" cp-a "* ]]; then
  mkdir "$scratch/ref"
  run git archive -o "$scratch/ref.tar" "$commit"
  run tar -xf "$scratch/ref.tar" -C "$scratch/ref"
  rm -f "$scratch/ref.tar"
  printf 'ref_entries=%s\n' "$(find "$scratch/ref" ! -type d | wc -l)" >>"$scratch/metadata.txt"
fi
printf 'round\tposition\tvariant\tmake_ms\tstatus_ms\tready_ms\tmake_log\tstatus_log\tload_before\tload_after\n' >"$scratch/samples.tsv"
printf 'round\tvariant\tstage\tms\n' >"$scratch/stages.tsv"

# Remove only this benchmark's private generated trees and registry, never input.
discard() {
  rm -rf "$scratch/src.ws"
  run git worktree prune
  run git for-each-ref --format='%(refname:short)' refs/heads/
  local branches
  branches=$(cat "$log.stdout")
  local branch
  while IFS= read -r branch; do
    if [[ $branch =~ ^b[0-9]+$ ]]; then run git branch -q -D "$branch"; fi
  done <<<"$branches"
  rm -f "$src/.checkpoints/workspaces/"ws-*.json
}
n=0
for ((round=0; round<=runs; round++)); do
  for ((position=0; position<${#variants[@]}; position++)); do
    index=$position
    if ((round % 2)); then index=$((${#variants[@]} - 1 - position)); fi
    variant=${variants[$index]}
    n=$((n + 1)); name="b$n"; out="$scratch/src.ws/$name"
    mkdir -p "$scratch/src.ws"
    flags=("${synced_flags[@]}")
    if [[ $variant == *-no-sync ]]; then flags=(--no-sync); fi
    if [[ $variant == ckpt-* ]]; then
      rm -rf "$src/.checkpoints"
      run "$bin" init --project bench
      if [[ $variant == ckpt-warm* || $variant == ckpt-incremental* ]]; then
        seed=$commit
        if [[ $variant == ckpt-incremental* ]]; then seed=$old_rev; fi
        run "$bin" ws new "seed$n" --path "$scratch/src.ws/seed$n" --rev "$seed" --detach --no-sync
        discard
        mkdir -p "$scratch/src.ws"
      fi
    fi
    load_before=$(cut -d' ' -f1-3 /proc/loadavg)
    if [[ $variant == git ]]; then
      timed git worktree add -q -b "$name" "$out" "$commit"
    elif [[ $variant == git-parallel ]]; then
      timed git -c checkout.workers=0 worktree add -q -b "$name" "$out" "$commit"
    elif [[ $variant == cp-a ]]; then
      timed cp -a "$scratch/ref" "$out"
    else
      timed "$bin" ws new "$name" --path "$out" --rev "$commit" "${flags[@]}" --json
      if ! grep -qx '  "method": "fast",' "$log.stdout"; then
        echo "bench: fast path missing, see $log.*" >&2; exit 1
      fi
      imported=true
      if [[ $variant == ckpt-warm* ]]; then imported=false; fi
      grep -qx "  \"imported\": $imported," "$log.stdout" || { echo "bench: wrong import, see $log.stdout" >&2; exit 1; }
    fi
    make=$elapsed; make_log=$log
    if [[ $variant == cp-a ]]; then
      # No git metadata in a copy: status is not applicable, ready is the copy.
      load_after=$(cut -d' ' -f1-3 /proc/loadavg)
      printf '%s\t%s\t%s\t%s\t-\t%s\t%s\t-\t%s\t%s\n' "$round" "$position" "$variant" "$make" "$make" "$make_log" "$load_before" "$load_after" >>"$scratch/samples.tsv"
      discard
      continue
    fi
    if [[ $variant == ckpt-* ]]; then
      python3 - "$log.stdout" "$round" "$variant" >>"$scratch/stages.tsv" <<'STAGES'
import json, sys
for stage, ms in json.load(open(sys.argv[1]))["elapsed_ms"].items():
    print(sys.argv[2], sys.argv[3], stage, ms, sep="\t")
STAGES
    fi
    run nice git -C "$out" status --porcelain
    status=$elapsed; status_log=$log
    [[ ! -s $log.stdout ]] || { echo "bench: dirty tree, see $log.stdout" >&2; exit 1; }
    run git -C "$out" rev-parse HEAD
    [[ $(cat "$log.stdout") == "$commit" ]] || { echo "bench: wrong HEAD" >&2; exit 1; }
    load_after=$(cut -d' ' -f1-3 /proc/loadavg)
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$round" "$position" "$variant" "$make" "$status" "$((make + status))" "$make_log" "$status_log" "$load_before" "$load_after" >>"$scratch/samples.tsv"
    discard
  done
done
sha256sum -c "$scratch/binary.sha256"
python3 - "$scratch/samples.tsv" "$scratch/stages.tsv" <<'SUMMARY' >"$scratch/summary.txt"
import csv, statistics, sys
rows = list(csv.DictReader(open(sys.argv[1]), delimiter="\t"))
print("variant make_median status_median ready_median ready_min ready_max (ms; excludes round 0; cp-a has no status)")
for variant in dict.fromkeys(r["variant"] for r in rows):
    samples = [r for r in rows if r["variant"] == variant and int(r["round"]) > 0]
    values = [statistics.median(int(r[k]) for r in samples) if samples[0][k] != "-" else "-"
              for k in ("make_ms", "status_ms", "ready_ms")]
    ready = [int(r["ready_ms"]) for r in samples]
    print(variant, *values, min(ready), max(ready))
stages = [r for r in csv.DictReader(open(sys.argv[2]), delimiter="\t") if int(r["round"]) > 0]
print("\nvariant stage median_ms (ckpt's own elapsed_ms; dotted steps nest, steps may overlap)")
for variant in dict.fromkeys(r["variant"] for r in stages):
    for stage in dict.fromkeys(r["stage"] for r in stages if r["variant"] == variant):
        print(variant, stage, statistics.median(int(r["ms"]) for r in stages if r["variant"] == variant and r["stage"] == stage))
SUMMARY
cat "$scratch/summary.txt"
# Optional syscall evidence is separate from measured samples.
if [[ ${BENCH_STRACE:-0} == 1 ]]; then
  mkdir -p "$scratch/src.ws"
  # Only git variants may have run: the store is made here then.
  if [[ ! -d "$src/.checkpoints" ]]; then run "$bin" init --project bench; fi
  run "$bin" ws new trace-seed --path "$scratch/src.ws/trace-seed" --rev "$commit" --no-sync
  run sync
  run strace -f -c -o "$scratch/strace-ckpt.txt" "$bin" ws new traced --path "$scratch/src.ws/traced" --rev "$commit" --no-sync
  run sync
  run strace -f -c -o "$scratch/strace-ckpt-synced.txt" "$bin" ws new traced-synced --path "$scratch/src.ws/traced-synced" --rev "$commit"
  run sync
  run strace -f -c -o "$scratch/strace-git.txt" git worktree add -q -b gtraced "$scratch/src.ws/gtraced" "$commit"
fi
{ printf 'uptime_end=%s\n' "$(uptime)"; grep '^Cached:' /proc/meminfo; } >>"$scratch/metadata.txt"
printf 'complete\n' >"$scratch/SUCCESS"
echo "samples and provenance retained: $scratch"
