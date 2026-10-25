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
dirty() {
  echo changed >> a.txt; echo new > untracked.txt; mkdir -p ign sub/deep
  echo i > ign/x; echo l > t.log; echo k > keep.log; echo d > sub/deep/f
  rm src/b.txt; chmod -x run.sh; rm sym; ln -s b.txt sym
  echo staged > staged.txt; G add staged.txt
  echo more >> docs/c.md; G add docs/c.md; echo more2 >> docs/c.md
  rm -rf "dir with space"; mkdir emptydir
}

# --- index and work-tree states ------------------------------------------
( base d_basic; dirty )
( base d_clean )
( base d_v4; dirty; G update-index --index-version 4 )
( base d_v2; dirty; G update-index --index-version 2 )
( base d_v3; dirty; G update-index --skip-worktree lines.txt; echo edited >> lines.txt
  echo ni > newintent.txt; G add -N newintent.txt )
( base d_assume; dirty; G update-index --assume-unchanged lines.txt; echo edited >> lines.txt )
( base d_uc; G update-index --untracked-cache; G status >/dev/null; echo n > nu.txt; G status >/dev/null; echo m >> a.txt )
( base d_fsm; printf '#!/bin/sh\nprintf "\\0"\n' > ../fsmhook.sh; chmod +x ../fsmhook.sh
  G config core.fsmonitor "$E/fsmhook.sh"; G update-index --fsmonitor; G status >/dev/null
  echo changed-after >> a.txt; G config --unset core.fsmonitor )
( base d_sparse_plain; G sparse-checkout init --no-cone; G sparse-checkout set '/docs/' '/a.txt'; echo e >> docs/c.md )
( base d_modeonly; chmod +x a.txt; touch lines.txt )
( base d_filemode_off; G config core.filemode false; chmod +x a.txt; chmod -x run.sh; touch lines.txt )
( base d_typechg; rm a.txt; mkdir a.txt; echo in > a.txt/in; rm src/b.txt; ln -s /etc/passwd src/b.txt )
( base d_racy; echo a >> a.txt; G add a.txt; echo b >> a.txt )
( base d_odd; printf 'odd\n' > $'nl\nname'; printf 'q\n' > '"quote".txt'; printf 'b\n' > $'tab\tname'
  printf 'bs\n' > 'back\slash'; G add -A; G commit -qm odd; echo m >> $'nl\nname'; printf 'u\n' > $'un\nt' )
( base d_crlf; G config core.autocrlf true; printf 'w1\r\nw2\r\n' > win.txt; G add win.txt; G commit -qm win
  printf 'w1\r\nw2\r\nw3\r\n' > win.txt; printf 'unix\n' > unix.txt; G add unix.txt; G commit -qm unix
  echo n >> unix.txt; rm win.txt; printf 'w1\r\nw2\r\n' > win.txt; touch unix.txt a.txt )
( base d_attr; printf '*.txt text eol=crlf\n*.bin -text\n' > .gitattributes; G add .gitattributes; G commit -qm attr
  printf 'b\r\n' > f.txt; echo c > g.bin; G add f.txt g.bin; G commit -qm f; touch f.txt g.bin; printf 'b\n' > f.txt )
( base d_ignored_tracked; echo t.log > t.log; G add -f t.log; G commit -qm f; echo more >> t.log; echo e > ign_untr.log
  printf 'x\n' >> .git/info/exclude; echo secret.dat >> .git/info/exclude; echo s > secret.dat )
( base d_many; mkdir m; for i in $(seq 1 6000); do echo $i > m/f$i; done; G add -A; G commit -qm many
  echo x >> m/f17; rm m/f5000; echo y > m/new; touch m/f1 m/f2 )
( base d_ita_tracked; G add -N a.txt; echo more >> a.txt )
( base d_empty_changed; echo notempty > empty.txt; : > a2.txt )

# --- history shapes ---------------------------------------------------------
( base d_pack; for i in $(seq 1 60); do seq 1 $((i*20)) > big.txt; echo $i >> a.txt; G commit -qam c$i; done
  G gc -q --aggressive --prune=now; echo z >> big.txt; echo y > tmpnew )
( base d_pack_ref_delta; for i in $(seq 1 40); do seq 1 $((i*30)) > big.txt; echo $i >> a.txt; G add -A; G commit -qm c$i; done
  G -c pack.useOfsDelta=false repack -adfq --depth=40 --window=50; G prune-packed; echo z >> big.txt )
( base d_stash; echo s >> a.txt; G stash -q; echo t >> a.txt; G stash -q; echo u >> a.txt; echo n > new.txt; G add new.txt; G stash -q -u 2>/dev/null; echo v >> a.txt )
( base d_reflog; G checkout -q --detach; echo d1 > d1.txt; G add .; G commit -qm d1; echo d2 > d2.txt; G add .; G commit -qm d2
  G checkout -q main; G commit -q --amend -m amended; G branch -q tmp; echo t > t.txt; G add t.txt; G commit -qm tmpc
  G reset -q --hard HEAD~1; G tag -a v1 -m ann; G tag light; G branch -qD tmp )
( base d_remote; G init -q --bare ../d_remote.git; G remote add origin ../d_remote.git; G push -q origin main
  echo n > n.txt; G add .; G commit -qm local; G branch -q --set-upstream-to=origin/main main
  G checkout -qb feat; echo f > f.txt; G add .; G commit -qm feat; G remote set-head origin main; G pack-refs --all
  G config --add remote.origin.url ../d_remote.git; G remote add up https://example.invalid/x.git )
( base d_upstream_gone; G init -q --bare ../d_upstream_gone.git; G remote add origin ../d_upstream_gone.git; G push -q origin main
  G branch -q --set-upstream-to=origin/main main; G update-ref -d refs/remotes/origin/main )
( base d_detached; G checkout -q --detach HEAD~1; echo c > c1; G add .; G commit -qm det; echo more >> a.txt )
( mkdir d_unborn; cd d_unborn; G init -q )
( mkdir d_unborn_staged; cd d_unborn_staged; G init -q; echo u > u.txt; G add u.txt; echo v > v.txt )
( base d_unborn_branch; G checkout -q --orphan newb; echo o >> a.txt )
( base d_conflict; G checkout -qb o; echo o > a.txt; G commit -qam o; G checkout -q main; echo m > a.txt; G commit -qam m; G merge o >/dev/null 2>&1; echo u > untr )
( base d_tags; G tag -a atag -m x; G tag treetag "HEAD^{tree}"; G tag -a ann2 -m y atag; true )
( base d_dangling_symref; G -c core.logAllRefUpdates=false update-ref refs/remotes/origin/main HEAD; G -c core.logAllRefUpdates=false symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main
  G -c core.logAllRefUpdates=false update-ref -d refs/remotes/origin/main; true )
( base d_worktrees; G worktree add -q ../d_wt1 -b wt1; G worktree add -q --detach ../d_wt2
  G worktree add -q ../d_wt3 -b wt3; rm -rf ../d_wt3; G worktree add -q ../d_wt4 -b wt4; G worktree lock --reason 'because' ../d_wt4
  cd ../d_wt1; echo w >> a.txt; echo wu > wu.txt; echo c >> a2.txt; G add a2.txt; G commit -qm wtc )
( base d_wtcfg; G config extensions.worktreeConfig true; G config core.repositoryformatversion 1; G worktree add -q ../d_wtc -b wtc
  cd ../d_wtc; G config --worktree core.filemode false; chmod +x a.txt; echo q >> b.txt )
( base d_sepgit; mkdir ../d_sepgit.gd; rm -rf .git; G init -q --separate-git-dir ../d_sepgit.gd . ; G add -A; G commit -qm sep; echo m >> a.txt )
( base d_shallowsrc; for i in 1 2 3; do echo $i >> a.txt; G commit -qam s$i; done )
( G clone -q --depth 1 file://$E/d_shallowsrc d_shallow; cd d_shallow; echo mod >> a.txt; echo u > un.txt )
( base d_sub; mkdir ../d_subsrc; cd ../d_subsrc; G init -q; echo s > s.txt; G add .; G commit -qm s; cd ../d_sub
  G submodule add -q ../d_subsrc sub; G commit -qm sub; echo dirty >> sub/s.txt; echo un > sub/un.txt )
( base d_nested; mkdir nested; cd nested; G init -q; echo n > n.txt; cd ..; echo o > other.txt )

# --- repositories the reader must refuse ----------------------------------
( base d_split; G config core.splitIndex true; G update-index --split-index; echo s >> a.txt; echo n > nn.txt; G add nn.txt
  echo m >> nn.txt; echo c2 >> src/b.txt; G add src/b.txt; G update-index --split-index; echo z >> docs/c.md )
( base d_sparse; mkdir -p x/y; echo q > x/y/z; G add .; G commit -qm x; G sparse-checkout init --cone --sparse-index
  G sparse-checkout set docs; echo e >> docs/c.md; echo u > docs/untr )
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
( base d_bad_head; echo garbage > .git/HEAD )
( base d_bad_head_sym; echo 'ref: HEAD' > .git/HEAD )
( base d_bad_packed; G pack-refs --all; printf 'zzz refs/heads/x\n' >> .git/packed-refs )
( base d_bad_ref; echo nothex > .git/refs/heads/broken )
( base d_missing_tree; t=$(G rev-parse 'HEAD^{tree}'); rm -f .git/objects/${t:0:2}/${t:2} )
( base d_missing_parent; t=$(G rev-parse "HEAD^{tree}"); p=$(G commit-tree -p HEAD -m p $t); c=$(G commit-tree -p $p -m c $t); G update-ref refs/heads/side $c; rm -f .git/objects/${p:0:2}/${p:2} )
( base d_bad_index; printf '\xff' | dd of=.git/index bs=1 seek=40 conv=notrunc 2>/dev/null )
( base d_trunc_index; truncate -s -7 .git/index )
( base d_empty_index_file; : > .git/index )
( base d_corrupt_loose; t=$(G rev-parse 'HEAD^{tree}'); f=.git/objects/${t:0:2}/${t:2}; chmod u+w $f; printf 'garbage' > $f )
( base d_pack_trailer; G gc -q --prune=now; p=$(ls .git/objects/pack/*.pack | head -1); chmod u+w $p; printf '\x00' | dd of=$p bs=1 seek=$(( $(stat -c %s $p) - 3 )) conv=notrunc 2>/dev/null )
( base d_idx_flip; G gc -q --prune=now; p=$(ls .git/objects/pack/*.idx | head -1); chmod u+w $p; printf '\xff' | dd of=$p bs=1 seek=1100 conv=notrunc 2>/dev/null )
( base d_gitlink_symlink; G gc -q; mv .git ../d_gitlink_symlink.real; ln -s ../d_gitlink_symlink.real .git )
( base d_reflog_bad; printf 'garbage\n' >> .git/logs/HEAD )
ls
