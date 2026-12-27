#!/usr/bin/env bash
# An isolated walkthrough. Every path belongs to this temporary demo.
set -euo pipefail
if (( $# > 1 )) || [[ $# == 1 && $1 != --overview ]]; then
  echo "Usage: $0 [--overview]" >&2
  exit 2
fi
bin=$(command -v "${CKPT_BIN:-ckpt}") || { echo 'Set CKPT_BIN to the ckpt executable.' >&2; exit 2; }
bin=$(realpath "$bin")
demo=$(mktemp -d /tmp/ckpt-demo.XXXXXXXX)
trap 'rm -rf -- "$demo"' EXIT
export HOME="$demo" XDG_STATE_HOME="$demo/state" XDG_CONFIG_HOME="$demo/config" GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
unset GIT_DIR GIT_COMMON_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS GIT_TEMPLATE_DIR CKPT_SUDO_SCAN CKPT_AGENT_SESSION
mkdir "$demo/project"
cd "$demo/project"
git init -q -b main
printf 'target/\n.env\n' >.gitignore
echo 'base' >service.txt
git add .gitignore service.txt
git -c user.name=Demo -c user.email=demo@example.invalid commit -qm initial
git update-ref refs/remotes/origin/main HEAD
git worktree add -q -b auth ../auth
git worktree add -q -b draft ../draft
mkdir ../auth/target
echo 'Signature: 8a477f597d28d172789f06886806bc55' >../auth/target/CACHEDIR.TAG
dd if=/dev/zero of=../auth/target/example.o bs=1M count=16 status=none
echo 'remember the retry limit' >../auth/handoff.md
echo 'DEMO=true' >../auth/.env
echo 'draft in index' >../draft/service.txt
git -C ../draft add service.txt
echo 'later edit' >../draft/service.txt
if [[ ${1:-} == --overview ]]; then
  echo 'Private demo. One agent is editing a draft while another left build output.'
  mkdir -p ../builds/draft/debug
  echo '{}' >../builds/draft/.rustc_info.json
  "$bin" projects add . >/dev/null
  "$bin" builds add . "$demo/builds" >/dev/null
  "$bin" agent start "$demo/draft" --agent editor --task 'Preserve both drafts' --target "$demo/builds/draft" >/dev/null
  "$bin" cleanup --idle 0s || [[ $? == 3 ]]
  test "$(git -C ../draft show :service.txt)" = 'draft in index'
  test "$(cat ../draft/service.txt)" = 'later edit'
  [[ -f ../auth/handoff.md && -f ../auth/.env && -f ../auth/target/example.o ]]
  echo 'Both drafts, the ignored setting, the handoff note and the build file survived the preview.'
  exit 0
fi
cat <<'NOTE'
Disposable demo. All example files disappear when you exit.
Inspect auth by number, then use s followed by its number and a to review.
Use handoff and yes to try quarantine. You'll be offered a way to undo it.
The staged draft must stay put.
A host that hides processes may block selection. Use q to leave.
NOTE
rc=0
"$bin" cleanup -i . --idle 0s || rc=$?
test "$(git -C ../draft show :service.txt)" = 'draft in index'
test "$(cat ../draft/service.txt)" = 'later edit'
echo 'Checked the staged draft and the later edit.'
if [[ ! -d ../auth && -d .checkpoints ]]; then
  "$bin" cleanup history . --find auth
  read -r -p 'Type restore to undo quarantine here, or press Enter to finish. ' answer || answer=
  if [[ "$answer" == restore ]]; then
    "$bin" ws reclaim auth --move-back --store "$demo/project/.checkpoints"
    test "$(cat ../auth/.env)" = 'DEMO=true'
    test "$(cat ../auth/handoff.md)" = 'remember the retry limit'
    test ! -e ../auth/target/example.o
    test "$(git -C ../auth branch --show-current)" = auth
    echo 'The handoff note, ignored .env and Git branch are back. The 16 MiB build file is gone.'
  fi
fi
exit "$rc"
