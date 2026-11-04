#!/usr/bin/env bash
# Time to a BUILT, ready agent workspace: a fresh `ckpt ws new` against
# recycling a released tree that was built at an older commit.
#
#   scripts/bench-ws-recycle.sh <git repo> <old rev> <new rev>
#
# Makes a private clone of the repository and a ckpt store in it (with a
# `.ckptignore` naming `target/`, and a saved project head), then, for each
# build-directory layout in BENCH_TARGET (default "inside outside"):
#
#   fresh    ckpt ws new fresh-<layout> --rev <new rev>, then the build
#   recycle  ckpt ws new old-<layout> --rev <old rev>, the build (untimed:
#            the previous agent's), a day of agent leftovers (.env, notes),
#            ckpt ws release; then ckpt ws new next-<layout> --recycle
#            --rev <new rev> --sudo-scan, then the build
#
# Layouts:
#   inside   the build output in the tree (CARGO_TARGET_DIR unset: target/)
#   outside  the build output outside it, keyed by the tree's path, as many
#            agent fleets set it up:
#            $BENCH_CACHE/target/<sha256 of the tree's path>
#
# Each build is BENCH_BUILD (default `cargo build --quiet`), wrapped in
# BENCH_WRAP when set (a lock the host's builds share, say), with
# RUSTC_WRAPPER removed unless BENCH_KEEP_WRAPPER=1 (a shared compiler cache
# would hide what the warm tree saves). The load average is printed before
# and after each timed step. The recycled tree is checked: `git status`
# clean, HEAD the new commit.
#
# BENCH_FLEET=1 builds the way a typical agent fleet does: CARGO_BUILD_JOBS
# (BENCH_JOBS, default 4), no incremental compilation, and a compiler cache
# (sccache, BENCH_SCCACHE or the one on PATH) PRIVATE to the round: its own
# SCCACHE_DIR in the scratch and its own server port, so a cache the host
# already runs is never read or written. Each round's cache starts empty and
# is filled by that round's builds (the previous agent's first), as a
# shared fleet cache would hold the old commit's units. BENCH_ROUNDS
# (default 1) repeats every layout.
#
# The order in each round: the previous agent's workspace at <old rev> and
# its build (untimed), then the fresh workspace and its build, then the
# recycle of the previous agent's tree and its build.
#
# BENCH_SYNC=0 passes --no-sync to both `ws new` and the recycle (git does
# not fsync a checkout by default either; the synced default is what a
# crash-safe tree costs).
#
# Needs passwordless sudo for --sudo-scan (a recycle refuses a tree it
# cannot show no process uses). Environment: BENCH_DIR (where the scratch
# goes; default $TMPDIR or /tmp), BENCH_CACHE (default
# $BENCH_DIR/.../cache), CKPT_PROFILE (default release).
set -euo pipefail

src_repo=${1:?usage: scripts/bench-ws-recycle.sh <git repo> <old rev> <new rev>}
old_rev=${2:?usage: scripts/bench-ws-recycle.sh <git repo> <old rev> <new rev>}
new_rev=${3:?usage: scripts/bench-ws-recycle.sh <git repo> <old rev> <new rev>}
repo=$(cd "$(dirname "$0")/.." && pwd)
profile=${CKPT_PROFILE:-release}
cargo build --quiet --profile "$profile" -p checkpoint-cli --manifest-path "$repo/Cargo.toml"
bin="${CARGO_TARGET_DIR:-$repo/target}/$profile/ckpt"
layouts=${BENCH_TARGET:-inside outside}
build_cmd=${BENCH_BUILD:-cargo build --quiet}
read -r -a wrap <<<"${BENCH_WRAP:-}"
sync_flag=()
[ "${BENCH_SYNC:-1}" = 0 ] && sync_flag=(--no-sync)

scratch=$(mktemp -d "${BENCH_DIR:-${TMPDIR:-/tmp}}/ckpt-bench-recycle.XXXXXX")
cache=${BENCH_CACHE:-$scratch/cache}
cleanup() {
  stop_sccache
  git -C "$scratch/src" worktree prune >/dev/null 2>&1 || true
  rm -rf "$scratch"
}
trap cleanup EXIT
# The builds keep the real toolchain and registry; ckpt and git get a
# private HOME, so no global git configuration changes what they write.
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
export RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
export HOME="$scratch/home"
mkdir -p "$HOME" "$cache"
export GIT_AUTHOR_NAME=bench GIT_AUTHOR_EMAIL=bench@example.com
export GIT_COMMITTER_NAME=bench GIT_COMMITTER_EMAIL=bench@example.com
[ "${BENCH_KEEP_WRAPPER:-0}" = 1 ] || unset RUSTC_WRAPPER
unset CARGO_TARGET_DIR
fleet=${BENCH_FLEET:-0}
rounds=${BENCH_ROUNDS:-1}
if [ "$fleet" = 1 ]; then
  sccache_bin=${BENCH_SCCACHE:-$(command -v sccache)}
  export CARGO_BUILD_JOBS=${BENCH_JOBS:-4} CARGO_INCREMENTAL=0
  export RUSTC_WRAPPER="$sccache_bin" SCCACHE_CACHE_SIZE=20G
  export SCCACHE_SERVER_PORT=$((40000 + RANDOM % 10000))
fi
stop_sccache() {
  [ "$fleet" = 1 ] && "$sccache_bin" --stop-server >/dev/null 2>&1 || true
}

git clone -q --no-local --no-checkout "$src_repo" "$scratch/src"
src="$scratch/src"
git -C "$src" checkout -q --detach "$new_rev"
old=$(git -C "$src" rev-parse "$old_rev")
new=$(git -C "$src" rev-parse "$new_rev")
drift=$(git -C "$src" diff --name-only "$old" "$new" | wc -l | tr -d ' ')
files=$(git -C "$src" ls-files | wc -l | tr -d ' ')
printf '/.checkpoints/\n/.ckptignore\n' >>"$src/.git/info/exclude"
printf 'target/\n' >"$src/.ckptignore"
(cd "$src" && "$bin" init --project bench >/dev/null && "$bin" save -m bench >/dev/null)

now_ns() { date +%s%N; }
load() { cut -d' ' -f1-3 /proc/loadavg; }
# Run "$@" in $1; print elapsed milliseconds.
timed_in() {
  local dir=$1 log="$scratch/last.log" start end
  shift
  start=$(now_ns)
  if ! (cd "$dir" && "$@") >"$log" 2>&1; then
    echo "bench: failed in $dir: $*" >&2
    tail -30 "$log" >&2
    return 1
  fi
  end=$(now_ns)
  echo $(((end - start) / 1000000))
}
target_for() {
  local tree=$1 layout=$2
  if [ "$layout" = outside ]; then
    echo "$cache/target/$(printf %s "$tree" | sha256sum | cut -d' ' -f1)"
  fi
}
build_in() {
  local tree=$1 layout=$2 target
  target=$(target_for "$tree" "$layout")
  if [ -n "$target" ]; then
    timed_in "$tree" env CARGO_TARGET_DIR="$target" "${wrap[@]}" $build_cmd
  else
    timed_in "$tree" "${wrap[@]}" $build_cmd
  fi
}
ckpt_ms() { timed_in "$src" "$bin" "$@"; }
path_of() { (cd "$src" && "$bin" ws path "$1"); }

echo "repository: $files tracked files; $old_rev -> $new_rev: $drift path(s) differ"
echo "build: ${BENCH_WRAP:+$BENCH_WRAP }$build_cmd; ${sync_flag[*]:-synced}"
for round in $(seq 1 "$rounds"); do
for layout in $layouts; do
  tag="$layout-$round"
  if [ "$fleet" = 1 ]; then
    stop_sccache
    export SCCACHE_DIR="$scratch/sccache-$tag"
    # Started here, not by the first compile: an auto-start can time out on
    # a loaded machine.
    "$sccache_bin" --start-server >/dev/null
  fi
  echo "== round $round, layout: $layout (load $(load))"
  ckpt_ms ws new "old-$tag" --rev "$old" "${sync_flag[@]}" >/dev/null
  prev=$(path_of "old-$tag")
  l0=$(load)
  t_old_build=$(build_in "$prev" "$layout")
  echo "old:     build at $old_rev ${t_old_build} ms (load $l0 -> $(load)) (the previous agent's; not counted)"
  printf 'SECRET=1\n' >"$prev/.env"
  mkdir -p "$prev/notes" && printf 'handoff\n' >"$prev/notes/HANDOFF.md"
  (cd "$src" && "$bin" ws release "old-$tag" >/dev/null)

  l0=$(load)
  t_new=$(ckpt_ms ws new "fresh-$tag" --rev "$new" "${sync_flag[@]}")
  fresh=$(path_of "fresh-$tag")
  l1=$(load)
  t_fresh_build=$(build_in "$fresh" "$layout")
  echo "fresh:   ws new ${t_new} ms (load $l0); build ${t_fresh_build} ms (load $l1 -> $(load)); total $((t_new + t_fresh_build)) ms"

  l0=$(load)
  t_rec=$(ckpt_ms ws new "next-$tag" --recycle-from "old-$tag" --sudo-scan --rev "$new" --json "${sync_flag[@]}")
  cp "$scratch/last.log" "$scratch/recycle-$tag.json"
  next=$(path_of "next-$tag")
  [ "$next" = "$prev" ] || { echo "bench: the recycle did not take $prev (took $next)" >&2; exit 1; }
  [ -z "$(git -C "$next" status --porcelain)" ] || { echo "bench: git status is not clean" >&2; exit 1; }
  [ "$(git -C "$next" rev-parse HEAD)" = "$new" ] || { echo "bench: HEAD is not $new_rev" >&2; exit 1; }
  l1=$(load)
  t_rec_build=$(build_in "$next" "$layout")
  counts=$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(" ".join(f"{k} {d[k]}" for k in ("removed","written","kept","rehashed")), "; steps", d["elapsed_ms"])' "$scratch/recycle-$tag.json")
  echo "recycle: ws new --recycle ${t_rec} ms ($counts; load $l0); build ${t_rec_build} ms (load $l1 -> $(load)); total $((t_rec + t_rec_build)) ms"
  echo "saved:   $(((t_new + t_fresh_build) - (t_rec + t_rec_build))) ms per workspace"
  # Free the disk before the next case.
  rm -rf "$fresh" "$next" "$cache/target" "${SCCACHE_DIR:-$scratch/none}"
  git -C "$src" worktree prune
done
done
