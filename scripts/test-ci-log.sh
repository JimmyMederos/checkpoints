#!/usr/bin/env bash
# Regression fixtures for the skip gate and Cargo's failure summaries.
set -euo pipefail
check="$(dirname "$0")/check-test-log.sh"
log=$(mktemp)
trap 'rm -f "$log"' EXIT

cat >"$log" <<'LOG'
test gitea_matches_git ... SKIP-LOUD: optional corpus absent for gitea_matches_git
SKIP-LOUD: optional corpus absent for linux_shallow_matches_git_and_refuses_history
SKIP-LOUD: optional corpus absent for checkpoints_snapshot_matches_git
SKIP-LOUD: optional corpus absent for status_on_the_linux_corpus_against_git
SKIP-BY-GIT git ["add", "owner-staged.txt"]: index is read-only
LOG
"$check" no-skips "$log"

for marker in \
    'SKIPPED: no git' \
    'SKIPPED (missing prerequisite)' \
    'SKIP mount_test: cannot create mount' \
    'SKIP-LOUD: could not create a junction' \
    'SKIP-LOUD: running as root, chmod-based denial is ineffective' \
    'WARNING: EACCES test skipped — running with privileges that bypass file modes' \
    'SKIP-LOUD: optional corpus absent for unlisted_test' \
    'SKIP-LOUD: could not create a symlink SKIP-LOUD: optional corpus absent for gitea_matches_git'
do
    printf 'test sample ... \033[1m%s\033[0m\r\n' "$marker" >"$log"
    if "$check" no-skips "$log" >/dev/null; then
        echo "skip gate accepted: $marker" >&2
        exit 1
    fi
done

printf '%s\n' "error: test failed, to rerun pass \`-p example --test test_one\`" >"$log"
[ "$("$check" failed-target-count "$log")" = 1 ]
printf '%s\n' "error: 1 target failed:" "    \`-p example --test test_one\`" >>"$log"
[ "$("$check" failed-target-count "$log")" = 1 ]
printf 'error: 2 targets failed:\n' >>"$log"
[ "$("$check" failed-target-count "$log")" = 2 ]
printf '%s\n' "error: could not compile \`example\`" >"$log"
[ -z "$("$check" failed-target-count "$log")" ]
