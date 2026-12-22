#!/bin/bash
# Edge-case repositories for the differential test, built with a trusted git
# and no hostile configuration. Usage: mkedge.sh <empty-or-new-dir>
#
# Every repository is a sibling directory of <dir> named d_<case>. Some are
# deliberately damaged or exotic: the test file lists what the reader must do
# with each (answer like git, or refuse with a typed reason).
E=$1
[ -n "$E" ] || { echo "usage: $0 dir" >&2; exit 2; }
mkdir -p "$E" && cd "$E" || exit 2
E=$(pwd)
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@t GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@t
export GIT_AUTHOR_DATE="2024-01-01T00:00:00Z" GIT_COMMITTER_DATE="2024-01-01T00:00:00Z"
G() { git -c init.defaultBranch=main -c protocol.file.allow=always -c gc.auto=0 -c core.fsmonitor= "$@"; }

base() { # $1 = dir
  mkdir -p "$1"; cd "$1" || return; G init -q; mkdir -p src docs "dir with space"
  echo one > a.txt; echo two > src/b.txt; echo three > docs/c.md; echo x > "dir with space/f g.txt"
  printf 'u\xc3\xa9\n' > $'caf\xc3\xa9.txt'
  printf 'l1\nl2\n' > lines.txt; ln -s a.txt sym; printf '#!/bin/sh\n' > run.sh; chmod +x run.sh
  : > empty.txt
  printf 'ign/\n*.log\n!keep.log\n' > .gitignore
  G add -A; G commit -qm base; echo two > a2.txt; G add a2.txt; G commit -qm two
}
( base d_clean )
( base d_odd; printf 'odd\n' > $'nl\nname'; printf 'q\n' > '"quote".txt'; printf 'b\n' > $'tab\tname'
  printf 'bs\n' > 'back\slash'; G add -A; G commit -qm odd )
( base d_many; mkdir m; for i in $(seq 1 6000); do echo $i > m/f$i; done; G add -A; G commit -qm many )

# --- history shapes ---------------------------------------------------------
( base d_pack; for i in $(seq 1 60); do seq 1 $((i*20)) > big.txt; echo $i >> a.txt; G add -A; G commit -qm c$i; done
  G gc -q --aggressive --prune=now )
( base d_pack_ref_delta; for i in $(seq 1 40); do seq 1 $((i*30)) > big.txt; echo $i >> a.txt; G add -A; G commit -qm c$i; done
  G -c pack.useOfsDelta=false repack -adfq --depth=40 --window=50; G prune-packed )
( base d_remote; G init -q --bare ../d_remote.git; G remote add origin ../d_remote.git; G push -q origin main
  echo n > n.txt; G add .; G commit -qm local; G branch -q --set-upstream-to=origin/main main
  G checkout -qb feat; echo f > f.txt; G add .; G commit -qm feat; G remote set-head origin main; G pack-refs --all )
( base d_detached; G checkout -q --detach HEAD~1; echo c > c1; G add .; G commit -qm det )
( mkdir d_unborn; cd d_unborn; G init -q )
( base d_unborn_branch; G checkout -q --orphan newb )
( base d_tags; G tag -a atag -m x; G tag treetag "HEAD^{tree}"; G tag -a ann2 -m y atag; true )
( base d_dangling_symref; G -c core.logAllRefUpdates=false update-ref refs/remotes/origin/main HEAD; G -c core.logAllRefUpdates=false symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main
  G -c core.logAllRefUpdates=false update-ref -d refs/remotes/origin/main; true )
( base d_worktrees; G worktree add -q ../d_wt1 -b wt1; G worktree add -q --detach ../d_wt2
  cd ../d_wt1; echo c >> a2.txt; G add a2.txt; G commit -qm wtc )
( base d_wtcfg; G config extensions.worktreeConfig true; G config core.repositoryformatversion 1; G worktree add -q ../d_wtc -b wtc
  cd ../d_wtc; G config --worktree core.filemode false )
( base d_sepgit; mkdir ../d_sepgit.gd; rm -rf .git; G init -q --separate-git-dir ../d_sepgit.gd . ; G add -A; G commit -qm sep )
( base d_shallowsrc; for i in 1 2 3; do echo $i >> a.txt; G commit -qam s$i; done )
( G clone -q --depth 1 file://$E/d_shallowsrc d_shallow )
( base d_sub; mkdir ../d_subsrc; cd ../d_subsrc; G init -q; echo s > s.txt; G add .; G commit -qm s; cd ../d_sub
  G submodule add -q ../d_subsrc sub; G commit -qm sub )

# --- repositories the reader must refuse ----------------------------------
( G init -q --object-format=sha256 d_sha256; cd d_sha256; echo s > s.txt; G add s.txt; G commit -qm s; echo t > t.txt )
( G init -q --ref-format=reftable d_reftable; cd d_reftable; echo s > s.txt; G add s.txt; G commit -qm s )
( base d_partialsrc; G config uploadpack.allowFilter true; G config uploadpack.allowAnySHA1InWant true )
( G clone -q --filter=blob:none --no-checkout file://$E/d_partialsrc d_partial; cd d_partial; G checkout -q main 2>/dev/null; true )
( base d_barecfg; G config core.bare true )
( base d_replace; G replace HEAD HEAD~1 )
( base d_replace_packed; G replace HEAD HEAD~1; G pack-refs --all )
( base d_grafts; G rev-parse HEAD > .git/info/grafts )
( base d_ext; G config core.repositoryformatversion 1; G config extensions.foo bar )
( base d_ext0; G config extensions.foo bar )
( base d_ver2; G config core.repositoryformatversion 2 )
( base d_alt; echo /nonexistent/objects > .git/objects/info/alternates )
( base d_include; printf '[include]\n\tpath = x.cfg\n' >> .git/config; : > .git/x.cfg )
( base d_includeif; printf '[includeIf "gitdir:/"]\n\tpath = x.cfg\n' >> .git/config; : > .git/x.cfg )
( base d_badconfig; printf '[core\n\tx = y\n' >> .git/config )
( base d_badbool; G config core.filemode maybe )
( base d_bad_head; echo garbage > .git/HEAD )
( base d_bad_head_sym; echo 'ref: HEAD' > .git/HEAD )
( base d_bad_packed; G pack-refs --all; printf 'zzz refs/heads/x\n' >> .git/packed-refs )
( base d_bad_ref; echo nothex > .git/refs/heads/broken )
( base d_missing_tree; t=$(G rev-parse 'HEAD^{tree}'); rm -f .git/objects/${t:0:2}/${t:2} )
( base d_corrupt_loose; t=$(G rev-parse 'HEAD^{tree}'); f=.git/objects/${t:0:2}/${t:2}; chmod u+w $f; printf 'garbage' > $f )
( base d_pack_trailer; G gc -q --prune=now; p=$(ls .git/objects/pack/*.pack | head -1); chmod u+w $p; printf '\x00' | dd of=$p bs=1 seek=$(( $(stat -c %s $p) - 3 )) conv=notrunc 2>/dev/null )
( base d_idx_flip; G gc -q --prune=now; p=$(ls .git/objects/pack/*.idx | head -1); chmod u+w $p; printf '\xff' | dd of=$p bs=1 seek=1100 conv=notrunc 2>/dev/null )
( base d_gitlink_symlink; G gc -q; mv .git ../d_gitlink_symlink.real; ln -s ../d_gitlink_symlink.real .git )
ls
