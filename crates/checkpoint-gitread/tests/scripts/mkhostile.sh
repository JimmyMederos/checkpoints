#!/bin/bash
# A repository whose configuration names a marker-writing program at every
# hook point git has. Running any of them touches a file in <dir>.marks.
# Usage: mkhostile.sh <dir> [noinclude]
#
# With `noinclude` the [include] stanza is left out: the reader refuses any
# config with an include, so the variant without it is what lets every other
# call run over the same traps.
set -e
D=$1; MODE=${2:-full}
[ -n "$D" ] || { echo "usage: $0 dir [noinclude]" >&2; exit 2; }
mkdir -p "$(dirname "$D")"; D=$(cd "$(dirname "$D")" && pwd)/$(basename "$D")
M=$D.marks
rm -rf "$D" "$M"; mkdir -p "$M" "$D"
P=$(dirname "$D"); B=$(basename "$D")
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
# mk <name>: write $P/$B.<name>.sh that touches $M/<name>, print its path
mk() { f="$P/$B.$1.sh"; printf '#!/bin/sh\ntouch "%s/%s"\ncat\n' "$M" "$1" > "$f"; chmod +x "$f"; echo "$f"; }

SUBSRC=$D.subsrc; rm -rf "$SUBSRC"; mkdir -p "$SUBSRC"
git -C "$SUBSRC" init -q -b main; echo s > "$SUBSRC/s.txt"; git -C "$SUBSRC" add .
git -C "$SUBSRC" -c user.name=t -c user.email=t@t commit -qm s
cd "$D"; git init -q -b main
echo hello > a.txt; printf 'x\r\ny\r\n' > crlf.txt; printf 'p\n' > b.p; printf 'd\n' > c.d
ln -s a.txt link; printf '#!/bin/sh\n' > run.sh; chmod +x run.sh
cat > .gitattributes <<EOA
a.txt filter=x
*.p filter=pp
c.d diff=ext
* text=auto
EOA
git -c protocol.file.allow=always submodule add -q "$SUBSRC" sub
git add -A; git -c user.name=t -c user.email=t@t commit -qm init
echo more >> a.txt; git add a.txt; git -c user.name=t -c user.email=t@t commit -qm second
echo stashme >> run.sh; git stash -q

CLEAN=$(mk clean); SMUDGE=$(mk smudge); PROC=$(mk process); FSM=$(mk fsmonitor); INC=$(mk include)
DIFFX=$(mk diffext); ASK=$(mk askpass); SSH=$(mk ssh); CRED=$(mk cred); PAGER=$(mk pager)
GPG=$(mk gpg); SUBCLEAN=$(mk subclean); ALIAS=$(mk alias); TEXTCONV=$(mk textconv)
mkdir -p "$P/$B.hooks"
cat >> .git/config <<EOC
[filter "x"]
	clean = $CLEAN
	smudge = $SMUDGE
	required = true
[filter "pp"]
	process = $PROC
	clean = $CLEAN
[core]
	fsmonitor = $FSM
	askPass = $ASK
	sshCommand = $SSH
	pager = $PAGER
	editor = $PAGER
	hooksPath = $P/$B.hooks
[diff]
	external = $DIFFX
[diff "ext"]
	command = $DIFFX
	textconv = $TEXTCONV
[credential]
	helper = $CRED
[gpg]
	program = $GPG
[alias]
	status = !$ALIAS
[remote "origin"]
	url = https://example.invalid/x.git
	fetch = +refs/heads/*:refs/remotes/origin/*
[branch "main"]
	remote = origin
	merge = refs/heads/main
EOC
if [ "$MODE" != noinclude ]; then
  printf '[include]\n\tpath = ../../%s.inc.cfg\n' "$B" >> .git/config
  printf '[filter "inc"]\n\tclean = %s\n[core]\n\tfsmonitor = %s\n' "$INC" "$INC" > "$P/$B.inc.cfg"
fi
# the submodule's own config (its git dir is under .git/modules/sub) names a filter and fsmonitor
SUBGIT=.git/modules/sub
printf '[filter "x"]\n\tclean = %s\n[core]\n\tfsmonitor = %s\n' "$SUBCLEAN" "$SUBCLEAN" >> $SUBGIT/config
printf '* filter=x\n' > sub/.gitattributes
for h in pre-commit post-checkout post-merge pre-push post-index-change fsmonitor-watchman reference-transaction post-rewrite post-commit; do
  printf '#!/bin/sh\ntouch "%s/hook-%s"\n' "$M" "$h" > ".git/hooks/$h"; chmod +x ".git/hooks/$h"
  cp ".git/hooks/$h" "$P/$B.hooks/$h"
done
cp .git/hooks/post-index-change $SUBGIT/hooks/post-index-change 2>/dev/null || true
# make files stat-dirty so a content comparison is needed (same bytes, new mtime)
sleep 1; touch a.txt b.p c.d crlf.txt run.sh sub/s.txt
echo untracked > new.txt; echo "ign.log" > .gitignore; echo i > ign.log
echo "hostile repo at $D, markers in $M"
