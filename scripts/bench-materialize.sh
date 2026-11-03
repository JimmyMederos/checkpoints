#!/usr/bin/env bash
# Writing a checkpoint out as a NEW directory, against git doing the same.
#
#   scripts/bench-materialize.sh <git repo> [runs]
#
# Makes a private clone of the repository's HEAD (so git and ckpt hold the
# same tree), creates a ckpt store in it and saves once, then times `runs`
# rounds (default 7) of, each into a new directory on the same filesystem:
#
#   git-worktree     git worktree add --detach <dir> HEAD
#   git-clone        git clone --local --no-checkout + git checkout HEAD
#   ckpt             ckpt materialize main <dir>            (synced)
#   ckpt-no-sync     ckpt materialize main <dir> --no-sync
#   restore-files    ckpt restore-files --root <empty dir>  (only with
#                    BENCH_RESTORE_FILES=1; the old way, slow)
#
# Every round runs each variant once, in that order, with the page cache
# warm (one untimed warm-up round first) and `sync` before each timed
# command, so a synced variant pays for its own writes and not for the
# previous variant's. Prints the median and the minimum wall time and
# files/s at the median. git does not fsync a checkout by default
# (core.fsync), so `ckpt-no-sync` is the like-for-like comparison and `ckpt`
# is what a crash-safe tree costs.
#
# Environment: BENCH_DIR (where the scratch goes; default $TMPDIR or /tmp:
# use the filesystem you care about), CKPT_PROFILE (default release),
# CKPT_THREADS (passed as --threads), BENCH_RESTORE_FILES=1.
set -euo pipefail

src_repo=${1:?usage: scripts/bench-materialize.sh <git repo> [runs]}
runs=${2:-7}
repo=$(cd "$(dirname "$0")/.." && pwd)
profile=${CKPT_PROFILE:-release}
cargo build --quiet --profile "$profile" -p checkpoint-cli --manifest-path "$repo/Cargo.toml"
bin="${CARGO_TARGET_DIR:-$repo/target}/$profile/ckpt"

scratch=$(mktemp -d "${BENCH_DIR:-${TMPDIR:-/tmp}}/ckpt-bench-mat.XXXXXX")
cleanup() {
  git -C "$scratch/src" worktree prune >/dev/null 2>&1 || true
  rm -rf "$scratch"
}
trap cleanup EXIT

git clone -q --no-local --no-checkout "$src_repo" "$scratch/src"
git -C "$scratch/src" checkout -q --detach HEAD
files=$(git -C "$scratch/src" ls-files | wc -l | tr -d ' ')
kib=$(du -sk --exclude=.git "$scratch/src" | cut -f1)
(
  cd "$scratch/src"
  HOME="$scratch" "$bin" init --project bench >/dev/null
  HOME="$scratch" "$bin" save -m bench >/dev/null
)
# What the checkpoint holds (files + links), from one untimed materialize.
probe=$(cd "$scratch/src" && HOME="$scratch" "$bin" materialize main "$scratch/probe" --no-sync --json)
rm -rf "$scratch/probe"
field() { printf '%s' "$probe" | grep -o "\"$1\": *[0-9]*" | grep -o '[0-9]*$'; }
saved=$(($(field files) + $(field links)))

threads=()
if [[ -n ${CKPT_THREADS:-} ]]; then threads=(--threads "$CKPT_THREADS"); fi

now_ns() { date +%s%N; }
# Run "$@" once, untimed setup excluded; print elapsed milliseconds.
timed() {
  local log="$scratch/last.log" start end
  sync
  start=$(now_ns)
  if ! "$@" >"$log" 2>&1; then
    echo "bench: failed: $*" >&2
    tail -20 "$log" >&2
    return 1
  fi
  end=$(now_ns)
  echo $(((end - start) / 1000000))
}

run_variant() {
  local variant=$1 out=$2
  case $variant in
  git-worktree) timed git -C "$scratch/src" worktree add -q --detach "$out" HEAD ;;
  git-clone) timed sh -c 'git clone -q --local --no-checkout "$1" "$2" && git -C "$2" checkout -q --detach HEAD' \
    sh "$scratch/src" "$out" ;;
  ckpt) (cd "$scratch/src" && HOME="$scratch" timed "$bin" materialize main "$out" "${threads[@]}") ;;
  ckpt-no-sync) (cd "$scratch/src" && HOME="$scratch" timed "$bin" materialize main "$out" --no-sync "${threads[@]}") ;;
  restore-files)
    mkdir "$out"
    (cd "$scratch/src" && HOME="$scratch" timed "$bin" restore-files main --root "$out" --accept-different-root --yes)
    ;;
  esac
}

discard() {
  local variant=$1 out=$2
  if [[ $variant == git-worktree ]]; then
    git -C "$scratch/src" worktree remove --force "$out" >/dev/null 2>&1 || rm -rf "$out"
    git -C "$scratch/src" worktree prune
  else
    rm -rf "$out"
  fi
}

variants=(git-worktree git-clone ckpt ckpt-no-sync)
if [[ ${BENCH_RESTORE_FILES:-0} == 1 ]]; then variants+=(restore-files); fi

declare -A results
for round in $(seq 0 "$runs"); do
  for variant in "${variants[@]}"; do
    out="$scratch/out-$variant"
    ms=$(run_variant "$variant" "$out")
    discard "$variant" "$out"
    # Round 0 is the warm-up.
    if ((round > 0)); then results[$variant]+="$ms"$'\n'; fi
  done
done

median() { sort -n | awk 'NF {a[++n]=$1} END {print a[int((n+1)/2)]}'; }
minimum() { sort -n | awk 'NF {print; exit}'; }

echo "tree: $src_repo at $(git -C "$scratch/src" rev-parse --short HEAD): $files files in git, $saved in the checkpoint, $((kib / 1024)) MiB"
echo "scratch: $scratch ($(df -P "$scratch" | awk 'NR==2 {print $1}')), $runs runs after one warm-up, ckpt $profile"
printf '%-14s %10s %10s %12s\n' variant median_ms min_ms files/s
for variant in "${variants[@]}"; do
  med=$(printf '%s' "${results[$variant]}" | median)
  min=$(printf '%s' "${results[$variant]}" | minimum)
  rate=$(awk -v f="$files" -v ms="$med" 'BEGIN { if (ms > 0) printf "%.0f", f * 1000 / ms; else print "-" }')
  printf '%-14s %10s %10s %12s\n' "$variant" "$med" "$min" "$rate"
done
