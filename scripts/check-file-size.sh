#!/usr/bin/env bash
# File-size ratchet: no tracked Rust file may exceed LIMIT lines.
#
# Files that were already over the limit when the ratchet went in are listed
# in scripts/file-size-allowlist.txt with their size at that time. A listed
# file may shrink but never grow, and the list must match the tree exactly:
#
#   - an unlisted file over LIMIT fails (split it);
#   - a listed file larger than its recorded size fails (it grew);
#   - a listed file smaller than its recorded size fails until the number is
#     lowered, so the ratchet only ever tightens;
#   - a listed file that is gone or back under LIMIT fails until its line is
#     removed.
#
# `scripts/check-file-size.sh --update` lowers recorded sizes and removes
# entries that are no longer needed. It never adds a file or raises a size:
# that is a deliberate edit to the allowlist, made by hand and reviewed.
set -euo pipefail
cd "$(dirname "$0")/.."

LIMIT=1000
allowlist=scripts/file-size-allowlist.txt
update=0
case "${1:-}" in
    --update) update=1 ;;
    "") ;;
    *) echo "usage: $0 [--update]" >&2; exit 2 ;;
esac

declare -A allowed=()
while read -r size path; do
    case "$size" in ''|'#'*) continue ;; esac
    allowed[$path]=$size
done < "$allowlist"

declare -A actual=()
while IFS= read -r -d '' path; do
    actual[$path]=$(wc -l < "$path")
done < <(git ls-files -z -- '*.rs')

fail=0
for path in "${!actual[@]}"; do
    lines=${actual[$path]}
    if [ "$lines" -gt "$LIMIT" ] && [ -z "${allowed[$path]:-}" ]; then
        echo "$path: $lines lines, over the $LIMIT-line limit; split it"
        fail=1
    fi
done

declare -a kept=()
for path in "${!allowed[@]}"; do
    recorded=${allowed[$path]}
    lines=${actual[$path]:-}
    if [ -z "$lines" ]; then
        [ $update = 1 ] || { echo "$path: listed in $allowlist but no longer tracked; remove its line"; fail=1; }
    elif [ "$lines" -le "$LIMIT" ]; then
        [ $update = 1 ] || { echo "$path: now $lines lines, within the limit; remove its line from $allowlist"; fail=1; }
    elif [ "$lines" -gt "$recorded" ]; then
        echo "$path: grew from $recorded to $lines lines; listed files may only shrink"
        fail=1
        kept+=("$recorded $path")
    elif [ "$lines" -lt "$recorded" ]; then
        [ $update = 1 ] || { echo "$path: shrank from $recorded to $lines lines; lower its number in $allowlist (or run $0 --update)"; fail=1; }
        kept+=("$lines $path")
    else
        kept+=("$recorded $path")
    fi
done

if [ $update = 1 ]; then
    {
        sed -n '/^#/p' "$allowlist"
        printf '%s\n' "${kept[@]}" | sort -k2
    } > "$allowlist.tmp"
    mv "$allowlist.tmp" "$allowlist"
    echo "updated $allowlist (${#kept[@]} entries)"
fi
exit $fail
