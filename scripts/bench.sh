#!/usr/bin/env bash
# Wall-clock benchmark of the core verbs against any directory tree.
#
#   scripts/bench.sh <tree> [runs]
#
# Builds the release CLI (or the profile named by CKPT_PROFILE), then for
# each run: cold save into a fresh store, no-change save, save after
# touching one file, materialize the checkpoint
# into an empty directory (prove --into), and diff on the clean tree. The
# tree is only read (the one-file change happens in a scratch copy). A second
# pair of measurements (cold_ign20, nochange_ign20) repeats the cold and
# no-change saves with a realistic 20-pattern .ckptignore in the root, to
# show what the ignore matcher costs per entry. Prints the median of each
# measurement. Uses bash's `time` so it runs anywhere bash
# does.
set -euo pipefail

tree=${1:?usage: scripts/bench.sh <tree> [runs]}
runs=${2:-3}
repo=$(cd "$(dirname "$0")/.." && pwd)
# CKPT_PROFILE=dist benchmarks the `dist` build profile instead of `release`.
profile=${CKPT_PROFILE:-release}
cargo build --quiet --profile "$profile" -p checkpoint-cli --manifest-path "$repo/Cargo.toml"
bin="${CARGO_TARGET_DIR:-$repo/target}/$profile/ckpt"

scratch=$(mktemp -d "${TMPDIR:-/tmp}/ckpt-bench.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
# Work on a private copy so the one-file edit never touches the input, and so
# every run starts from the same bytes on the same filesystem as the store.
cp -R "$tree" "$scratch/src"
rm -rf "$scratch/src/.git" "$scratch/src/.checkpoints"
files=$(find "$scratch/src" -type f | wc -l | tr -d ' ')
bytes=$(du -sk "$scratch/src" | cut -f1)

TIMEFORMAT=%R
# Prints the wall time; on failure prints the command and its output to
# stderr and fails, so a refused step can never vanish into a blank result.
measure() {
  local log="$scratch/last.log"
  { time "$@" >"$log" 2>&1; } 2>&1 && return 0
  echo "bench: failed: $*" >&2
  tail -20 "$log" >&2
  return 1
}
median() { sort -n | awk '{a[NR]=$1} END {print a[int((NR+1)/2)]}'; }

declare -A results
for run in $(seq "$runs"); do
  store="$scratch/store-$run"
  "$bin" init --store "$store" --project bench >/dev/null
  results[cold_save]+="$(cd "$scratch/src" && measure "$bin" save --store "$store" --files --root .)"$'\n'
  results[nochange_save]+="$(cd "$scratch/src" && measure "$bin" save --store "$store" --files --root .)"$'\n'
  one=$(find "$scratch/src" -type f -print -quit)
  printf 'bench %s\n' "$run" >>"$one"
  results[onefile_save]+="$(cd "$scratch/src" && measure "$bin" save --store "$store" --files --root .)"$'\n'
  results[materialize]+="$(measure "$bin" prove --store "$store" --into "$scratch/out-$run" --keep --no-tree)"$'\n'
  results[diff_clean]+="$(cd "$scratch/src" && measure "$bin" diff --store "$store" --root .)"$'\n'
  rm -rf "$store" "$scratch/out-$run"
  # The same tree under an ordinary 20-pattern .ckptignore: every entry is
  # tested against all twenty. Removed again so the next run starts from the
  # same bytes.
  printf '%s\n' target/ node_modules/ dist/ build/ .next/ .cache/ __pycache__/ \
    '*.pyc' '*.log' '*.tmp' '*.swp' '*.o' '*.class' .DS_Store Thumbs.db \
    /coverage .venv/ vendor/bundle/ '*.min.map' '**/generated/tmp' \
    >"$scratch/src/.ckptignore"
  store="$scratch/store-ign-$run"
  "$bin" init --store "$store" --project bench >/dev/null
  results[cold_ign20]+="$(cd "$scratch/src" && measure "$bin" save --store "$store" --files --root .)"$'\n'
  results[nochange_ign20]+="$(cd "$scratch/src" && measure "$bin" save --store "$store" --files --root .)"$'\n'
  rm -rf "$store" "$scratch/src/.ckptignore"
done

echo "tree: $tree ($files files, ${bytes} KiB), runs: $runs, median seconds"
for key in cold_save nochange_save onefile_save materialize diff_clean cold_ign20 nochange_ign20; do
  printf '  %-14s %s\n' "$key" "$(printf '%s' "${results[$key]}" | median)"
done
