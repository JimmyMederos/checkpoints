#!/usr/bin/env bash
# Run the staged native macOS test binaries on one APFS volume.
#
#   scripts/macos-staged-tests.sh <volume tmp dir> <sensitive|insensitive>
#
# Each binary in scripts/macos-staged-tests.txt must list at least its
# minimum number of tests, and every listed test must run and pass: no
# ignored, filtered or missing test passes this check. TMPDIR points into
# the volume, so the tests' temporary trees are on it, and
# CKPT_TEST_APFS_CASE tells the name-semantics test which case rule to
# expect.
set -euo pipefail

tmp=${1:?usage: macos-staged-tests.sh <volume tmp dir> <sensitive|insensitive>}
case_rule=${2:?usage: macos-staged-tests.sh <volume tmp dir> <sensitive|insensitive>}
list="$(dirname "$0")/macos-staged-tests.txt"
export TMPDIR="$tmp" CKPT_TEST_APFS_CASE="$case_rule"

status=0
while read -r package target minimum; do
    case "$package" in '' | '#'*) continue ;; esac
    listed=$(cargo test --locked -q -p "$package" --test "$target" -- --list --format terse 2>/dev/null |
        grep -c ': test$' || true)
    if [ "$listed" -lt "$minimum" ]; then
        echo "::error::$package/$target lists $listed tests on the $case_rule volume, fewer than $minimum"
        status=1
        continue
    fi
    out=$(mktemp)
    if ! cargo test --locked -p "$package" --test "$target" -- --test-threads=4 >"$out" 2>&1; then
        tail -n 80 "$out"
        echo "::error::$package/$target failed on the $case_rule volume"
        status=1
        continue
    fi
    summary=$(grep -E '^test result:' "$out" | tail -n 1)
    passed=$(sed -E 's/.* ([0-9]+) passed.*/\1/' <<<"$summary")
    if [ "$passed" != "$listed" ] || ! grep -qE ' 0 failed; 0 ignored; 0 measured; 0 filtered out' <<<"$summary"; then
        echo "::error::$package/$target on the $case_rule volume: listed $listed, $summary"
        status=1
        continue
    fi
    echo "ok $package/$target on the $case_rule volume: $passed tests"
done <"$list"
exit $status
