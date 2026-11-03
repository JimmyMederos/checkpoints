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
#   ckpt-cold        ckpt ws new <name> --rev <rev> into a brand-new store
#                    (the import of the commit's tree is included); git status
#   ckpt-warm        ckpt ws new <name> --rev <rev>, tree already imported;
#                    git status
#   ckpt-incremental ckpt ws new <name> --rev <rev> into a store that holds
#                    an import of an older commit only (BENCH_OLD_REV, default
#                    <rev>~20): the fleet case, where most blobs are stored
#                    and only the changed ones are imported; git status
#
# ckpt variants run twice: synced (the default) and --no-sync. git does not
# fsync a checkout by default (core.fsync), so the --no-sync rows are the
# like-for-like comparison and the synced rows are what a crash-safe tree
# costs. Everything runs under `nice`, with the page cache warm and `sync`
# before each timed command. HOME points into the scratch directory for both
# tools, so neither reads your global git configuration.
#
# With BENCH_STRACE=1 it also prints `strace -f -c` syscall counts of one
# warm --no-sync `ckpt ws new` and of one `git worktree add`.
#
# Environment: BENCH_DIR (where the scratch goes; default $TMPDIR or /tmp:
# use the filesystem you care about), CKPT_PROFILE (default release).
set -euo pipefail

src_repo=${1:?usage: scripts/bench-ws-new.sh <git repo> [runs] [rev]}
runs=${2:-7}
rev=${3:-HEAD}
repo=$(cd "$(dirname "$0")/.." && pwd)
profile=${CKPT_PROFILE:-release}
cargo build --quiet --profile "$profile" -p checkpoint-cli --manifest-path "$repo/Cargo.toml"
bin="${CARGO_TARGET_DIR:-$repo/target}/$profile/ckpt"

scratch=$(mktemp -d "${BENCH_DIR:-${TMPDIR:-/tmp}}/ckpt-bench-wsnew.XXXXXX")
cleanup() {
  git -C "$scratch/src" worktree prune >/dev/null 2>&1 || true
  rm -rf "$scratch"
}
trap cleanup EXIT
export HOME="$scratch/home"
mkdir -p "$HOME"
export GIT_AUTHOR_NAME=bench GIT_AUTHOR_EMAIL=bench@example.com
export GIT_COMMITTER_NAME=bench GIT_COMMITTER_EMAIL=bench@example.com

git clone -q --no-local --no-checkout "$src_repo" "$scratch/src"
git -C "$scratch/src" checkout -q --detach "$rev"
commit=$(git -C "$scratch/src" rev-parse HEAD)
old_rev=$(git -C "$scratch/src" rev-parse "${BENCH_OLD_REV:-$commit~20}")
changed=$(git -C "$scratch/src" diff --name-only "$old_rev" "$commit" | wc -l | tr -d ' ')
files=$(git -C "$scratch/src" ls-files | wc -l | tr -d ' ')
kib=$(du -sk --exclude=.git "$scratch/src" | cut -f1)
printf '/.checkpoints/\n/.ckptignore\n' >>"$scratch/src/.git/info/exclude"

fresh_store() {
  rm -rf "$scratch/src/.checkpoints"
  (cd "$scratch/src" && "$bin" init --project bench >/dev/null)
}
fresh_store

now_ns() { date +%s%N; }
# Run "$@" (after a sync); print elapsed milliseconds.
timed() {
  local log="$scratch/last.log" start end
  sync
  start=$(now_ns)
  if ! nice "$@" >"$log" 2>&1; then
    echo "bench: failed: $*" >&2
    tail -20 "$log" >&2
    return 1
  fi
  end=$(now_ns)
  echo $(((end - start) / 1000000))
}
# The first `git status` in a new tree; fails the run if it is not clean.
status_ms() {
  local dir=$1 start end out
  start=$(now_ns)
  out=$(nice git -C "$dir" status --porcelain)
  end=$(now_ns)
  if [[ -n $out ]]; then
    echo "bench: $dir is not clean after the checkout:" >&2
    echo "$out" | head >&2
    return 1
  fi
  echo $(((end - start) / 1000000))
}

n=0
run_variant() {
  local variant=$1 make status
  n=$((n + 1))
  local name="b$n" out="$scratch/src.ws/b$n"
  case $variant in
  git)
    mkdir -p "$scratch/src.ws"
    make=$(timed git -C "$scratch/src" worktree add -q -b "$name" "$out" "$commit")
    ;;
  ckpt-cold* | ckpt-warm* | ckpt-incremental*)
    local sync=()
    if [[ $variant == *-no-sync ]]; then sync=(--no-sync); fi
    if [[ $variant == ckpt-cold* ]]; then fresh_store; fi
    if [[ $variant == ckpt-incremental* ]]; then
      # Untimed: a store that holds only the older commit's tree.
      fresh_store
      (cd "$scratch/src" && "$bin" ws new "old$n" --rev "$old_rev" --detach --no-sync >/dev/null)
      discard_all
    fi
    make=$(cd "$scratch/src" && timed "$bin" ws new "$name" --rev "$commit" "${sync[@]}")
    if ! grep -q "from the store" "$scratch/last.log"; then
      echo "bench: ws new did not take the fast path:" >&2
      cat "$scratch/last.log" >&2
      return 1
    fi
    ;;
  esac
  status=$(status_ms "$out")
  echo "$make $status"
}

discard_all() {
  rm -rf "$scratch/src.ws"
  git -C "$scratch/src" worktree prune
  { git -C "$scratch/src" for-each-ref --format='%(refname:short)' refs/heads/ |
    grep -E '^b[0-9]+$' || true; } | xargs -r git -C "$scratch/src" branch -q -D
  rm -f "$scratch/src/.checkpoints/workspaces/"ws-*.json
}

variants=(git ckpt-cold-no-sync ckpt-warm-no-sync ckpt-incremental-no-sync ckpt-cold ckpt-warm
  ckpt-incremental)
declare -A made status ready
for round in $(seq 0 "$runs"); do
  for variant in "${variants[@]}"; do
    read -r m s < <(run_variant "$variant")
    # Round 0 is the warm-up.
    if ((round > 0)); then
      made[$variant]+="$m"$'\n'
      status[$variant]+="$s"$'\n'
      ready[$variant]+="$((m + s))"$'\n'
    fi
    discard_all
  done
done

median() { sort -n | awk 'NF {a[++n]=$1} END {print a[int((n+1)/2)]}'; }
minimum() { sort -n | awk 'NF {print; exit}'; }

echo "tree: $src_repo at ${commit:0:12}: $files files, $((kib / 1024)) MiB; incremental from ${old_rev:0:12} ($changed paths differ)"
echo "load average at the end: $(cut -d' ' -f1-3 /proc/loadavg)"
echo "scratch: $scratch ($(df -P "$scratch" | awk 'NR==2 {print $1}')), $runs runs after one warm-up, ckpt $profile"
printf '%-20s %12s %12s %12s %12s\n' variant make_median status_med ready_median ready_min
for variant in "${variants[@]}"; do
  printf '%-20s %12s %12s %12s %12s\n' "$variant" \
    "$(printf '%s' "${made[$variant]}" | median)" \
    "$(printf '%s' "${status[$variant]}" | median)" \
    "$(printf '%s' "${ready[$variant]}" | median)" \
    "$(printf '%s' "${ready[$variant]}" | minimum)"
done

if [[ ${BENCH_STRACE:-0} == 1 ]] && command -v strace >/dev/null; then
  mkdir -p "$scratch/src.ws"
  (cd "$scratch/src" && "$bin" ws new warmup --rev "$commit" --no-sync >/dev/null)
  sync
  (cd "$scratch/src" && strace -f -c -o "$scratch/strace-ckpt.txt" "$bin" ws new traced --rev "$commit" --no-sync >/dev/null)
  sync
  strace -f -c -o "$scratch/strace-git.txt" git -C "$scratch/src" worktree add -q -b gtraced "$scratch/src.ws/gtraced" "$commit"
  echo
  echo "strace -f -c, ckpt ws new (warm, --no-sync), top 12 and total:"
  sed -n '3,14p' "$scratch/strace-ckpt.txt"
  tail -1 "$scratch/strace-ckpt.txt"
  echo
  echo "strace -f -c, git worktree add, top 12 and total:"
  sed -n '3,14p' "$scratch/strace-git.txt"
  tail -1 "$scratch/strace-git.txt"
fi
