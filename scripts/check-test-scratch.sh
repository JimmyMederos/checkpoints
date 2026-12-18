#!/usr/bin/env bash
# Fail if the tests left anything in their scratch directory (#166).
#
#   scripts/check-test-scratch.sh <dir>
#
# Every test removes the temporary directories and files it makes, also when
# an assertion fails. Run the suite with TMPDIR set to a directory that is
# empty and used by nothing else, then run this on that directory: anything
# left in it is a leak. It lists what is left, with each top-level entry's
# size and file count, so the test that made it is easy to find by its name.
set -euo pipefail

dir=${1:?usage: check-test-scratch.sh <dir>}
[ -d "$dir" ] || { echo "check-test-scratch: $dir is not a directory" >&2; exit 2; }

left=$(find "$dir" -mindepth 1 -maxdepth 1 -printf '%f\n' | LC_ALL=C sort)
if [ -z "$left" ]; then
    echo "check-test-scratch: $dir is empty"
    exit 0
fi

count=$(printf '%s\n' "$left" | wc -l)
echo "check-test-scratch: the tests left $count entries in $dir:"
while IFS= read -r name; do
    path=$dir/$name
    size=$(du -sh "$path" 2>/dev/null | cut -f1)
    files=$(find "$path" 2>/dev/null | wc -l)
    printf '  %s  (%s, %s entries)\n' "$name" "${size:-?}" "$files"
done <<< "$left"
# By the name without its numbers (pid, counter, clock): which helper leaks.
echo "check-test-scratch: by prefix:"
printf '%s\n' "$left" | sed -E 's/[-_.]?[0-9]+([-_.][0-9]+)*.*$//' | sort | uniq -c | sort -rn
if [ -n "${GITHUB_ACTIONS:-}" ]; then
    echo "::error::the tests left $count entries in their scratch directory $dir (see the list above)"
fi
exit 1
