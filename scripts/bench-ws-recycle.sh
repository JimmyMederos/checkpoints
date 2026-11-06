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
# Each build is BENCH_BUILD (default `cargo build --quiet`), a whitespace-separated
# command and arguments (no shell quoting or glob expansion), wrapped in
# BENCH_WRAP when set (a lock the host's builds share, say), with
# RUSTC_WRAPPER removed unless BENCH_KEEP_WRAPPER=1 (a shared compiler cache
# would hide what the warm tree saves). The load average is printed before
# and after each timed step. The recycled tree is checked: `git status`
# clean, HEAD the new commit.
#
# BENCH_FLEET=1 builds the way a typical agent fleet does: CARGO_BUILD_JOBS
# (BENCH_JOBS, default 4), no incremental compilation, and a compiler cache
# (sccache, BENCH_SCCACHE or the one on PATH) PRIVATE to the round: its own
# SCCACHE_DIR in the scratch and a private Unix socket, so a cache the host
# already runs is never read or written. Each round's cache starts empty and
# is filled by that round's builds (the previous agent's first), as a
# shared fleet cache would hold the old commit's units. BENCH_ROUNDS
# (default 1) repeats every layout.
#
# BENCH_ORDER=fresh-first|recycle-first|alternate (default alternate) controls
# measured arm order. In fleet mode each arm gets an independent copy of the
# previous build's compiler cache, so neither measured build warms the other.
# BENCH_SETUP is a trusted shell command run inside every workspace before its
# build; setup time is INCLUDED in ready totals. Totals sum workspace, setup
# and build timers; intervening validation and cache selection are excluded.
# Use setup to regenerate ignored
# build configuration, never to copy arbitrary previous-owner configuration.
# BENCH_BIN selects a prebuilt executable and skips building ckpt itself.
# The requested new commit is imported once, untimed, before measured rounds;
# both arms use a warm Git-tree import cache. The detached seed stays in scratch.
# BENCH_LOG_DIR names a NEW directory for retained raw step logs; defaults to
# BENCH_RECEIPT.logs when set, otherwise a separate temporary log directory.
# BENCH_RECEIPT names a NEW JSONL output file (no workspace paths or secrets).
# Receipts contain revision ids, order, layout, counts and stage timings.
#
# BENCH_SYNC=0 passes --no-sync to both `ws new` and the recycle. It omits
# tree-content barriers; ckpt metadata journals remain durable. This is not
# durability-equivalent to Git's usual checkout behavior.
#
# Requires Linux, Bash 4.4+, Git, Python 3 and GNU coreutils; fleet mode also
# requires sccache with SCCACHE_SERVER_UDS support. Inherited SCCACHE_* settings
# are ignored in fleet mode so remote cache configuration cannot leak in.
# Needs passwordless sudo for --sudo-scan (a recycle refuses a tree it
# cannot show no process uses). Environment: BENCH_DIR (where the scratch
# goes; default $TMPDIR or /tmp), BENCH_CACHE (default
# $BENCH_DIR/.../cache), CKPT_PROFILE (default release).
set -euo pipefail
shopt -s inherit_errexit

src_repo=${1:?usage: scripts/bench-ws-recycle.sh <git repo> <old rev> <new rev>}
old_rev=${2:?usage: scripts/bench-ws-recycle.sh <git repo> <old rev> <new rev>}
new_rev=${3:?usage: scripts/bench-ws-recycle.sh <git repo> <old rev> <new rev>}
repo=$(cd "$(dirname "$0")/.." && pwd)
profile=${CKPT_PROFILE:-release}
if [ -n "${BENCH_BIN:-}" ]; then
  bin=$(realpath "$BENCH_BIN")
  [ -x "$bin" ] || { echo 'BENCH_BIN must name an executable' >&2; exit 2; }
else
  cargo build --quiet --profile "$profile" -p checkpoint-cli --manifest-path "$repo/Cargo.toml"
  bin=$(realpath "${CARGO_TARGET_DIR:-$repo/target}/$profile/ckpt")
fi
binary_sha256=$(sha256sum "$bin" | cut -d' ' -f1)
order=${BENCH_ORDER:-alternate}
case "$order" in fresh-first|recycle-first|alternate) ;; *) echo 'Invalid BENCH_ORDER' >&2; exit 2;; esac
setup_cmd=${BENCH_SETUP:-:}
receipt=${BENCH_RECEIPT:-}
if [ -n "$receipt" ]; then
  receipt=$(realpath -m "$receipt")
  (set -o noclobber; : > "$receipt") || { echo 'BENCH_RECEIPT already exists or cannot be created' >&2; exit 2; }
  (set -o noclobber; printf 'RUNNING\n' > "$receipt.status") || { echo 'BENCH_RECEIPT.status already exists or cannot be created' >&2; exit 2; }
fi
layouts=${BENCH_TARGET:-inside outside}
build_cmd=${BENCH_BUILD:-cargo build --quiet}
read -r -a build_args <<<"$build_cmd"
[ "${#build_args[@]}" -gt 0 ] || { echo 'BENCH_BUILD is empty' >&2; exit 2; }
read -r -a wrap <<<"${BENCH_WRAP:-}"
sync_flag=()
[ "${BENCH_SYNC:-1}" = 0 ] && sync_flag=(--no-sync)

scratch=$(mktemp -d "${BENCH_DIR:-${TMPDIR:-/tmp}}/ckpt-bench-recycle.XXXXXX")
cache=
server_owned=0
server_generation=0
port_guard_pid=
port_guard_input=
cleanup() {
  local exit_code=$?
  trap - EXIT
  if declare -F stop_sccache >/dev/null; then
    if ! stop_sccache; then
      echo "bench: owned cache server did not stop; retaining $cache and $scratch" >&2
      [ "$exit_code" != 0 ] || exit_code=1
      server_owned=1
    fi
  fi
  if [ -n "$port_guard_pid" ]; then
    printf 'stop\n' >&"$port_guard_input" || true
    wait "$port_guard_pid" || true
  fi
  git -C "$scratch/src" worktree prune >/dev/null 2>&1 || true
  if [ "$server_owned" = 0 ]; then
    [ -z "$cache" ] || rm -rf "$cache"
    rm -rf "$scratch"
  fi
  if [ -n "$receipt" ]; then
    if [ "$exit_code" = 0 ]; then printf 'SUCCESS\n'; else printf 'FAILED exit=%s\n' "$exit_code"; fi > "$receipt.status"
  fi
  exit "$exit_code"
}
trap cleanup EXIT
cache_parent=${BENCH_CACHE:-$scratch/cache}
mkdir -p "$cache_parent"
cache=$(mktemp -d "$cache_parent/ckpt-recycle.XXXXXX")
logs=${BENCH_LOG_DIR:-${receipt:+$receipt.logs}}
if [ -n "$logs" ]; then
  logs=$(realpath -m "$logs")
  mkdir -p "$(dirname "$logs")"
  mkdir "$logs" || { echo 'BENCH_LOG_DIR must name a new directory' >&2; exit 2; }
else
  logs=$(mktemp -d "${BENCH_DIR:-${TMPDIR:-/tmp}}/ckpt-bench-recycle-logs.XXXXXX")
fi
echo "retained benchmark logs: $logs"
# The builds keep the real toolchain and registry; ckpt and git get a
# private HOME, so no global git configuration changes what they write.
export CARGO_HOME=${CARGO_HOME:-$HOME/.cargo}
export RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
export HOME="$scratch/home"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export XDG_CONFIG_HOME="$scratch/config" XDG_CACHE_HOME="$scratch/xdg-cache"
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS
mkdir -p "$HOME" "$cache"
export GIT_AUTHOR_NAME=bench GIT_AUTHOR_EMAIL=bench@example.com
export GIT_COMMITTER_NAME=bench GIT_COMMITTER_EMAIL=bench@example.com
[ "${BENCH_KEEP_WRAPPER:-0}" = 1 ] || unset RUSTC_WRAPPER
unset CARGO_TARGET_DIR
fleet=${BENCH_FLEET:-0}
rounds=${BENCH_ROUNDS:-1}
[[ "$rounds" =~ ^[1-9][0-9]*$ ]] || { echo 'BENCH_ROUNDS must be positive' >&2; exit 2; }
for layout in $layouts; do
  case "$layout" in inside|outside) ;; *) echo 'Invalid BENCH_TARGET' >&2; exit 2;; esac
done
[ -n "$layouts" ] || { echo 'BENCH_TARGET is empty' >&2; exit 2; }
if [ "$fleet" = 1 ]; then
  sccache_bin=$(realpath "$(command -v "${BENCH_SCCACHE:-sccache}")")
  [ -x "$sccache_bin" ] || { echo 'BENCH_SCCACHE must name an executable' >&2; exit 2; }
  for cache_env_name in "${!SCCACHE_@}"; do unset "$cache_env_name"; done
  export CARGO_BUILD_JOBS=${BENCH_JOBS:-4} CARGO_INCREMENTAL=0
  export RUSTC_WRAPPER="$sccache_bin" SCCACHE_CACHE_SIZE=20G
  export SCCACHE_SERVER_UDS="$scratch/sccache.sock"
  # Reserve (without listening on) a fallback TCP port for this run. An
  # older sccache that ignores UDS can neither connect to another server nor
  # bind this port. The owned coprocess exits when cleanup writes one byte.
  coproc BENCH_PORT_RESERVATION {
    python3 -u -c 'import socket, sys; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1], flush=True); sys.stdin.buffer.read(1)'
  }
  port_guard_pid=$BENCH_PORT_RESERVATION_PID
  port_guard_input=${BENCH_PORT_RESERVATION[1]}
  read -r SCCACHE_SERVER_PORT <&"${BENCH_PORT_RESERVATION[0]}"
  export SCCACHE_SERVER_PORT
fi
start_sccache() {
  server_generation=$((server_generation + 1))
  export SCCACHE_SERVER_UDS="$scratch/sccache-$server_generation.sock"
  [ ! -e "$SCCACHE_SERVER_UDS" ] || { echo 'bench: private cache socket already exists' >&2; return 1; }
  mkdir -p "$SCCACHE_DIR"
  local start_code=0
  "$sccache_bin" --start-server >/dev/null || start_code=$?
  # Only a socket created at our fresh private path establishes ownership.
  [ -S "$SCCACHE_SERVER_UDS" ] || { echo 'bench: sccache must support private Unix sockets; refusing' >&2; return 1; }
  server_owned=1
  return "$start_code"
}
stop_sccache() {
  [ "$server_owned" = 1 ] || return 0
  "$sccache_bin" --stop-server >/dev/null 2>&1 || return $?
  server_owned=0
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

# Saving source bytes does not establish the Git-tree import-cache entry.
# Warm it explicitly before either arm runs; keep the owned detached seed so
# cleanup cannot change the cache or add deletion work between measured arms.
(cd "$src" && "$bin" ws new bench-store-warm --detach --rev "$new" \
  --path "$scratch/store-cache-seed" --json "${sync_flag[@]}") \
  >"$logs/store-prewarm.json" 2>"$logs/store-prewarm.stderr"
python3 - "$logs/store-prewarm.json" "$new" <<'WARM'
import json, sys
with open(sys.argv[1]) as handle:
    result = json.load(handle)
if result.get('method') != 'fast' or result.get('commit') != sys.argv[2]:
    raise SystemExit('store prewarm did not materialize the requested commit through the fast path')
WARM
seed_status=$(git -C "$scratch/store-cache-seed" status --porcelain)
[ -z "$seed_status" ] || { echo 'bench: prewarm tree is not clean' >&2; exit 1; }
seed_head=$(git -C "$scratch/store-cache-seed" rev-parse HEAD)
[ "$seed_head" = "$new" ] || { echo 'bench: wrong prewarm HEAD' >&2; exit 1; }
echo 'store protocol: requested commit imported before measured rounds; both arms warm'

now_ns() { date +%s%N; }
load() { cut -d' ' -f1-3 /proc/loadavg; }
# Run "$@" in $1; print elapsed milliseconds.
timed_in() {
  local dir=$1 log start end
  log=$(mktemp "$logs/step.XXXXXX.log")
  shift
  start=$(now_ns)
  if ! (cd "$dir" && "$@") >"$log" 2>&1; then
    echo "bench: failed in $dir: $*" >&2
    tail -30 "$log" >&2
    return 1
  fi
  end=$(now_ns)
  cp "$log" "$scratch/last.log"
  echo $(((end - start) / 1000000))
}
target_for() {
  local tree=$1 layout=$2
  if [ "$layout" = outside ]; then
    echo "$cache/target/$(printf %s "$tree" | sha256sum | cut -d' ' -f1)"
  fi
}
setup_in() {
  local tree=$1 layout=$2 target
  target=$(target_for "$tree" "$layout")
  if [ -n "$target" ]; then
    timed_in "$tree" env CARGO_TARGET_DIR="$target" bash -c "$setup_cmd"
  else
    timed_in "$tree" bash -c "$setup_cmd"
  fi
}
select_cache() {
  [ "$fleet" = 1 ] || return 0
  stop_sccache
  export SCCACHE_DIR="$scratch/sccache-$tag-$1"
  cp -a "$scratch/sccache-$tag-seed" "$SCCACHE_DIR"
  start_sccache
}
build_in() {
  local tree=$1 layout=$2 target
  target=$(target_for "$tree" "$layout")
  if [ -n "$target" ]; then
    timed_in "$tree" env CARGO_TARGET_DIR="$target" "${wrap[@]}" "${build_args[@]}"
  else
    timed_in "$tree" "${wrap[@]}" "${build_args[@]}"
  fi
}
ckpt_ms() { timed_in "$src" "$bin" "$@"; }
path_of() { (cd "$src" && "$bin" ws path "$1"); }

echo "repository: $files tracked files; $old_rev -> $new_rev: $drift path(s) differ"
echo "build: ${BENCH_WRAP:+$BENCH_WRAP }$build_cmd; ${sync_flag[*]:-synced}"
echo "order: $order; setup included in ready total; fleet compiler cache: $fleet"
echo 'Fleet arms receive independent copies of the same previous-build compiler cache.'
for round in $(seq 1 "$rounds"); do
for layout in $layouts; do
  tag="$layout-$round"
  if [ "$fleet" = 1 ]; then
    stop_sccache
    export SCCACHE_DIR="$scratch/sccache-$tag"
    # Started here, not by the first compile: an auto-start can time out on
    # a loaded machine.
    start_sccache
  fi
  echo "== round $round, layout: $layout (load $(load))"
  ckpt_ms ws new "old-$tag" --rev "$old" "${sync_flag[@]}" >/dev/null
  prev=$(path_of "old-$tag")
  l0=$(load)
  t_old_setup=$(setup_in "$prev" "$layout")
  t_old_build=$(build_in "$prev" "$layout")
  echo "old:     setup ${t_old_setup} ms; build at $old_rev ${t_old_build} ms (load $l0 -> $(load)) (the previous agent's; not counted)"
  printf 'SECRET=1\n' >"$prev/.env"
  mkdir -p "$prev/notes" && printf 'handoff\n' >"$prev/notes/HANDOFF.md"
  (cd "$src" && "$bin" ws release "old-$tag" >/dev/null)

  if [ "$fleet" = 1 ]; then
    stop_sccache
    mv "$SCCACHE_DIR" "$scratch/sccache-$tag-seed"
  fi
  arm_order='fresh recycle'
  if [ "$order" = recycle-first ] || { [ "$order" = alternate ] && [ "$((round % 2))" = 0 ]; }; then
    arm_order='recycle fresh'
  fi
  for arm in $arm_order; do
    select_cache "$arm"
    if [ "$arm" = fresh ]; then
      t_new=$(ckpt_ms ws new "fresh-$tag" --rev "$new" "${sync_flag[@]}")
      fresh=$(path_of "fresh-$tag")
      fresh_status=$(git -C "$fresh" status --porcelain)
      [ -z "$fresh_status" ] || { echo 'bench: fresh git status is not clean' >&2; exit 1; }
      [ "$(git -C "$fresh" rev-parse HEAD)" = "$new" ] || { echo 'bench: wrong fresh HEAD' >&2; exit 1; }
      t_fresh_setup=$(setup_in "$fresh" "$layout")
      t_fresh_build=$(build_in "$fresh" "$layout")
      echo "fresh: ws new $t_new ms; setup $t_fresh_setup ms; build $t_fresh_build ms"
    else
      t_rec=$(ckpt_ms ws new "next-$tag" --recycle-from "old-$tag" --sudo-scan --rev "$new" --json "${sync_flag[@]}")
      cp "$scratch/last.log" "$scratch/recycle-$tag.json"
      next=$(path_of "next-$tag")
      [ "$next" = "$prev" ] || { echo 'bench: recycle changed slot path' >&2; exit 1; }
      recycle_status=$(git -C "$next" status --porcelain)
      [ -z "$recycle_status" ] || { echo 'bench: git status is not clean' >&2; exit 1; }
      [ "$(git -C "$next" rev-parse HEAD)" = "$new" ] || { echo 'bench: wrong recycled HEAD' >&2; exit 1; }
      t_rec_setup=$(setup_in "$next" "$layout")
      t_rec_build=$(build_in "$next" "$layout")
      echo "recycle: ws new $t_rec ms; setup $t_rec_setup ms; build $t_rec_build ms"
    fi
  done
  fresh_total=$((t_new + t_fresh_setup + t_fresh_build))
  recycle_total=$((t_rec + t_rec_setup + t_rec_build))
  echo "ready: fresh $fresh_total ms; recycle $recycle_total ms; saved $((fresh_total - recycle_total)) ms"
  if [ -n "$receipt" ]; then
    python3 - "$receipt" "$round" "$layout" "$arm_order" "$fleet" "${BENCH_SYNC:-1}" "$binary_sha256" "$old" "$new" "$t_new" "$t_fresh_setup" "$t_fresh_build" "$t_rec" "$t_rec_setup" "$t_rec_build" "$scratch/recycle-$tag.json" <<'PYRECEIPT'
import json, sys
path, round_, layout, order, fleet, sync, binary_sha256, old, new, *rest = sys.argv[1:]
values = list(map(int, rest[:-1]))
recycle = json.load(open(rest[-1]))
row = dict(round=int(round_), requested_layout=layout, order=order, fleet=fleet == '1', durable=sync != '0', binary_sha256=binary_sha256, old=old, new=new)
for arm, numbers in [('fresh', values[:3]), ('recycle', values[3:])]:
    row[arm] = dict(zip(['workspace_ms', 'setup_ms', 'build_ms'], numbers))
    row[arm]['ready_ms'] = sum(numbers)
row['store_cache_protocol'] = 'requested new commit pre-imported once before all measured rounds'
row['recycle_steps_ms'] = recycle.get('elapsed_ms', {})
row['recycle_counts'] = {key: recycle.get(key) for key in ['removed', 'written', 'kept', 'rehashed', 'synced_files']}
with open(path, 'a') as handle:
    handle.write(json.dumps(row, sort_keys=True) + '\n')
PYRECEIPT
  fi
  stop_sccache
  # Free the disk before the next case.
  rm -rf "$fresh" "$next" "$cache/target" "$scratch/sccache-$tag-seed" "$scratch/sccache-$tag-fresh" "$scratch/sccache-$tag-recycle"
  git -C "$src" worktree prune
done
done

# The recorded hash binds the executable for the complete run, not just setup.
[ "$(sha256sum "$bin" | cut -d' ' -f1)" = "$binary_sha256" ] || { echo 'bench: executable changed during run' >&2; exit 1; }
