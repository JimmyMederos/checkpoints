#!/usr/bin/env bash
# Verify that shipped `--profile dist` binaries contain none of the test-only
# environment hook names (issue #74 / docs/HAZARDS.md H181).
#
# Usage:
#   scripts/check-dist-no-test-seams.sh [binary ...]
#
# With no arguments, builds `ckpt` with `--locked --profile dist` and inspects
# `target/dist/ckpt`. Pass explicit binary paths to inspect already-built
# binaries (for example after building under a shared lock).
set -euo pipefail
cd "$(dirname "$0")/.."

command -v strings >/dev/null || {
    echo "check-dist-no-test-seams: 'strings' is required" >&2
    exit 2
}

if [ "$#" -eq 0 ]; then
    cargo build --locked --profile dist -p checkpoint-cli --bin ckpt
    set -- "${CARGO_TARGET_DIR:-target}/dist/ckpt"
fi

FORBIDDEN=(
    CHECKPOINT_CRASH_AT
    CHECKPOINT_ALLOW_CRASH_POINTS
    CHECKPOINT_PAUSE_AT
    CHECKPOINT_ALLOW_PAUSE_POINTS
    CHECKPOINT_PAUSE_SIGNAL
    CHECKPOINT_PAUSE_RELEASE
    CHECKPOINT_PAUSE_TIMEOUT_MS
    CHECKPOINT_RS_NOW_MS
    CHECKPOINT_TEST_BOOT_ID
    CHECKPOINT_ALLOW_TEST_HOOKS
    CHECKPOINT_RS_PASSWD_FILE
    CHECKPOINT_RS_FORCE_WIN32_ERROR
    CHECKPOINT_RS_TEST_GC_RECEIPT_LIMIT
    CHECKPOINT_TEST_WAIT_LIMIT_MS
    CHECKPOINT_TEST_OFFLINE_IS_RECALLED
)

pattern=$(IFS='|'; printf '%s' "${FORBIDDEN[*]}")

tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT

fail=0
for bin in "$@"; do
    if [ ! -f "$bin" ]; then
        echo "check-dist-no-test-seams: binary not found: $bin" >&2
        exit 2
    fi
    strings "$bin" >"$tmp"
    rc=0
    hits=$(grep -E "$pattern" "$tmp") || rc=$?
    if [ "$rc" -eq 0 ]; then
        echo "check-dist-no-test-seams: test-seam environment variable found in $bin:" >&2
        printf '%s\n' "$hits" >&2
        fail=1
    elif [ "$rc" -ne 1 ]; then
        exit "$rc"
    fi
done

if [ "$fail" -ne 0 ]; then
    exit 1
fi
echo "ok: no test-seam environment variables in $*"
