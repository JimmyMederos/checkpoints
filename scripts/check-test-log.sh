#!/usr/bin/env bash
# Check Cargo/libtest output from hosted and local CI.
set -euo pipefail

mode=${1:?usage: check-test-log.sh <no-skips|failed-target-count|failed-targets> <log>}
log=${2:?missing test log}
# Strip Cargo's colour escapes and Windows CRLF before matching.
plain() { sed -E $'s/\033\\[[0-9;]*m//g; s/\r$//' "$log"; }

case "$mode" in
    no-skips)
        plain | awk '
            # These four tests need operator-supplied Git corpora.
            {
                sub(/SKIP-LOUD: optional corpus absent for (gitea_matches_git|linux_shallow_matches_git_and_refuses_history|checkpoints_snapshot_matches_git|status_on_the_linux_corpus_against_git)$/, "")
            }
            # SKIP-BY-GIT describes an expected inapplicable matrix action.
            /SKIP(PED|-LOUD)?([[:space:](:]|$)/ || /WARNING: EACCES test skipped/ {
                print NR ":" $0
                skipped = 1
            }
            END { exit skipped }
        '
        ;;
    failed-target-count|failed-targets)
        plain | awk -v mode="$mode" '
            function add(selector) {
                sub(/^`/, "", selector)
                sub(/`$/, "", selector)
                if (!(selector in seen)) {
                    seen[selector] = 1
                    selectors[++count] = selector
                }
            }
            /^error: [0-9]+ targets? failed:$/ {
                total = $2
                in_summary = 1
                next
            }
            in_summary && /^[[:space:]]+`[^`]+`$/ {
                selector = $0
                sub(/^[[:space:]]+/, "", selector)
                add(selector)
                next
            }
            { in_summary = 0 }
            /^error: (test|doctest) failed, to rerun pass `[^`]+`$/ {
                selector = $0
                sub(/^error: (test|doctest) failed, to rerun pass /, "", selector)
                add(selector)
                single++
            }
            END {
                if (mode == "failed-targets") {
                    for (i = 1; i <= count; i++) print selectors[i]
                } else if (total) print total
                else if (single) print single
            }
        '
        ;;
    *) exit 2 ;;
esac
