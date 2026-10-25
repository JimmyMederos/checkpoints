#!/bin/bash
# A small repository with a bit of everything, for tests that need real
# bytes (no-exec, fuzz seeds): packed history with ofs-deltas, a stash, a
# linked worktree, a remote with an upstream, staged and unstaged edits.
# Usage: mkfixture.sh <dir>   (creates <dir>/main and <dir>/wt)
set -e
D=$1
[ -n "$D" ] || { echo "usage: $0 dir" >&2; exit 2; }
mkdir -p "$D"; cd "$D"; D=$(pwd)
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
G() { git -c init.defaultBranch=main -c protocol.file.allow=always -c gc.auto=0 -c core.fsmonitor= "$@"; }
G init -q --bare remote.git
G init -q main; cd main
mkdir -p src docs
for i in $(seq 1 25); do seq 1 $((i*15)) > src/big.txt; echo "$i" >> docs/log.md; echo "f$i" > "src/f$i.txt"; G add -A; G commit -qm "c$i"; done
G remote add origin ../remote.git; G push -q origin main; G branch -q --set-upstream-to=origin/main main
echo local > local.txt; G add local.txt; G commit -qm local
G gc -q --aggressive --prune=now
echo s1 >> docs/log.md; G stash -q
G checkout -q --detach HEAD~2; echo d >> docs/log.md; G commit -qam det; G checkout -q main
G worktree add -q ../wt -b wtb
cd ../wt; echo w >> docs/log.md; echo wu > wu.txt
cd ../main
echo staged > staged.txt; G add staged.txt; echo unstaged >> docs/log.md; echo un > untracked.txt
ls "$D"
