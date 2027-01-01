# Changelog

## Unreleased

## 0.1.3-rc.6

- Failed Linux archive attempts withdraw their own unpublished work on a
  handled error. Installed dependencies and ambiguous caches stay out of
  recommendations. Explicit output review remains available.
- Narrow a mixed recommendation with `--drive` and `--only`. Add
  `--estimate` to price compression and shared rescues before approving.
  Diagnostics distinguish incomplete inspections from an empty list.
- Launch a trusted job with `ckpt agent run --record` to save working files.
  Check coverage with `ckpt agent handoff ID --path FILE`. Ordinary sessions
  still make no saves.
- Live previews show progress in a terminal. `cleanup space` reports scan
  timings and retained history. `ckpt --version --json` advertises supported
  operations. Linux package checks now exercise Python and Node alongside Rust.

- On Linux, `ckpt cleanup recommend` previews clean quarantines and
  verified archives of individual build artifacts for one approval.
  Recover archived files in a fresh directory with `ckpt cleanup recover`.
- `cleanup review` separates primary and default history, matching changes
  and reported PRs. `cleanup space` estimates shared rescue payload and
  checks per-device budgets. Apply reports measured store growth.
- Preview a scoped Linux purge with
  `ckpt ws reclaim --stale --purge-only --dry-run`. Keep `--pick` to
  limit confirmation to specific due quarantines.

- On Linux, `ckpt cleanup review` lists local paths, branch changes and
  commits exclusive to a linked worktree. In the terminal reviewer,
  `batch` marks clean, merged trees for explicit review and owner handoff.
  [`ckpt cleanup space`](docs/STORAGE.md) estimates net savings by device.
- Compare or copy one verified file with `ckpt find --pick`. Agent finish
  and run now report outstanding work and recorded recovery points.

- [`ckpt find`](docs/FIND.md) searches saved filenames across local Linux
  recovery sources. `materialize --exact-id` checks the requested ID.
- Linux `ckpt agent handoff` reports the checkout, build reservation and
  explicitly recorded actions associated with a session. Try the isolated
  [agent recovery demo](README.md#start-here-on-linux).

- Linux cleanup adds `triage` in the terminal reviewer, local default-branch
  evidence, and storage estimates across toolchains. These hints grant
  no permission to exclude, trim or remove files.

- Experimental Linux `ckpt action` saves working files around trusted commands
  and paired agent calls. Review changes, recover to a new directory or
  preview selective undo and redo. History is local, outside the project and
  unencrypted. Read [the coverage and recovery guide](docs/ACTIONS.md) before use.
- Reject invalid UTF-8 and embedded NULs in `.ckptignore`, including
  inherited rules, before they can silently include private files.
  Skip a leading UTF-8 byte order mark (BOM). A quarantine started by
  an older version with a BOM policy stops before purge. Move the tree
  back and review the first rule before reclaiming again.
- `init` and `protect` leave exclusion rules to the user. Setup no longer
  writes a starter policy. Review existing rules, especially unanchored
  names such as `build/` that can exclude tracked source at any depth.
  The optional `init --json` field `suggested_ignore` replaces `starter_ignore`
  and describes proposed rules.

## 0.1.3-rc.5

- Linux build reservations refuse to pass nonempty targets with a known
  claim to a different checkout, including through Cargo environment
  variables and explicit paths. This prevents running another worktree's
  stale test binary. Choose `ckpt agent run --allocate` or an empty target.
- Linux release archives now have an offline acceptance check for agent
  coordination, cleanup and recovery.

## 0.1.3-rc.4

- On Linux, `ckpt agent run --register --allocate -- <command>` assigns
  a private Cargo target. Both run and start can reuse eligible builds
  in the same checkout. Concurrent worktrees get separate targets.
- `ckpt builds add <project> <parent> --allocate` enables automatic
  targets for a project. Use `--no-allocate` to turn them off. Upgrade
  all agents and timers before using allocation, which writes schema 4.

## 0.1.3-rc.3

- On Linux, `ckpt agent run --register -- <command>` manages a session
  around a foreground job. Start and run recognize existing Cargo targets
  under approved parents. Previously unowned output stays review-only.
  Upgrade all agents and timers together before using the new catalog.
- `ckpt builds run` keeps its claim after a signal, a change of checkout
  or target identity, or a background process surviving the command.

- Linux archives put `SKILL.md` next to the executable. `ckpt agent`
  prints the same instructions. Agent session responses include commands
  that work directly from the extracted folder without installing it.

## 0.1.3-rc.2

- Linux [agent sessions](docs/AGENT-SESSIONS.md) and build claims
  protect active checkouts from cleanup. Ownership changes invalidate
  earlier approvals. Upgrade all agents together before using sessions.
- `ckpt cleanup` now summarizes the largest review options, signs of
  unfinished work and possible squash merges. `ckpt cleanup plan`
  retains full detail. Matching committed files never release a tree.
- [External Cargo archives](docs/BUILD-RECLAIM.md) add explicit plan and
  apply commands for released, idle targets. Recovery uses the existing
  history and fresh-directory restore workflow.

## 0.1.3-rc.1

- Linux agents can [reserve external Cargo build directories](docs/AGENT-BUILDS.md)
  with `ckpt builds claim` and `release`, or wrap a command with
  `ckpt builds run`. Approved parents are scanned for older output too.
  The CLI and JSON reports show activity, ownership and disk usage.
  External builds have no automatic removal path.

- Linux [headless cleanup](docs/CLEANUP-PLAN.md#headless-linux) adds a
  read-only user timer, incremental scans of registered projects and an
  offline ranked report with `ckpt cleanup status`. A separate opt-in
  policy can quarantine clean, merged worktrees with an old recorded
  release. Use `ckpt cleanup recover` to verify and restore archived
  Cargo executables into a fresh directory.

- Linux cleanup scans independent linked worktrees in bounded parallel batches
  even when the repository also has managed workspaces. Process checks stay
  serial. Use `ckpt cleanup --archive-output` to preview a separate workflow
  for [verified gzip copies of excluded Cargo executables](docs/CLEANUP-PLAN.md#archive-excluded-cargo-executables).

- Linux cleanup recognizes fully tracked sample stores after comparing every
  entry with Git. The preview honors `CKPT_SUDO_SCAN=1` and shares one
  process scan across external worktrees. In `ckpt cleanup -i`, type
  `merged` to review clean handoffs first and `s page` to mark visible
  merged handoffs. Confirmation and recovery rules are unchanged.

## 0.1.2

- Measure linked worktrees on all three platforms with `ckpt cleanup inventory .`.
  Linux previews accept optional local session and pull request reports.
  Clients can preselect exact IDs with `-i --pick` for terminal confirmation.

- Use `ckpt cleanup --output-only` on Linux to keep the worktree and remove only detected output after review. Preview IDs are specific to the action. The terminal adds `suggest` and progress, history accepts `--find`, and apply reports observed filesystem space changes.

- **Find space in Git worktrees on Linux, even before your first save.**
  `ckpt cleanup .` previews one repository. Remember several with
  `ckpt projects add` and run `ckpt cleanup` whenever space runs low.
  [Selected cleanup](docs/CLEANUP-PLAN.md) requires fresh IDs and explicit
  confirmation. `ckpt cleanup -i` lets you sort, inspect and review a batch
  in the terminal. `ckpt cleanup history` prints recovery commands.

- **Staged Git changes block whole-tree reclaim.** A staged draft can differ
  from the working file and the commit. Preserve it in Git before retrying.
  A locked or unreadable index also blocks cleanup.
- **`ckpt protect status --verify` reads back the latest up-to-date saves.**
  Ordinary status reports freshness. A restored worktree awaiting its first
  scan now shows its saved checkpoint when its identity matches.
- **New stores use schema 3.0.** Existing 1.x and 2.x stores keep their format for ordinary saves.
  Protection writes require an [explicit upgrade](docs/UPGRADING.md) so an
  older writer cannot undo an automatic save. Stop writers, back up the store
  and update all machines first. Version 0.1.1 refuses the upgraded store.

- **`ckpt save` leaves out detected build output.** In a project without a `.ckptignore`
  it saved `target/`, `node_modules/` and the like. It leaves them out now, as `ckpt ws
  save` does, and names them; the `bin/` of .NET is still saved. An empty `.ckptignore`
  saves all of it. `load`, `restore-files` and `take` leave that output alone when the
  checkpoint is from before, and ask for `--confirm-unusual` before they replace any.
  See [docs/CLI.md](docs/CLI.md#ckptignore-what-a-save-leaves-out).
- **The saves of a removed worktree are kept for 90 days** (HAZARDS H215). After that `ckpt gc
  --yes` deletes them, and nothing runs that by itself; `ckpt gc` names each worktree first,
  and how to keep it. `ckpt protect --keep-removed <days|never>` sets the time.
- **`ckpt protect` saves every Git worktree of a project** (HAZARDS H213, H214; Linux), so
  that `git worktree remove` no longer loses an ignored `.env`. Run once in the project, it
  makes a store that only your account can open, saves the project, and then registers and
  saves each worktree that Git lists, whichever app made it. `ckpt protect --run` does that
  again for what changed, and `--auto` (below) by itself. A worktree that Git removed gets
  the new state `removed` and the command that brings its files back, and `ckpt protect
  status` looks at each worktree, and says what is not protected and why. A new worktree at
  the path of an old one no longer goes on with that one's saves. What the runs save is
  not in the journal: `ckpt undo` is still about what you did, and it leaves a worktree's
  head alone that has newer saves of a run. See
  [docs/CLI.md](docs/CLI.md#every-worktree-of-a-project-ckpt-protect).
- **A checkpoint stores only the part of its file list that changed.** Each save wrote the
  whole list again: 3.7 MB for one changed line in a project of 21,000 files, now 12 KB.
  Saves, `gc` and `verify` take less time on large projects and long histories. A part of
  the list that is missing or damaged costs the files in it, by name, and not the whole
  checkpoint; the next save of the same files writes it anew. Old checkpoints are not
  rewritten and are read as before.
  The first save after a store upgrade can make a checkpoint even if no
  file changed. Earlier development builds could already write split lists
  into 2.x stores. Keep older binaries away from those stores as well.
  In `verify --json` a finding
  about the list has `covers` (the files it is about), and there are two new values:
  `role: "list-part"` for what names a part, and `q: "list-part-reads"` for a part that is
  not one or is in a wrong place. See
  [docs/STORE-FORMAT.md](docs/STORE-FORMAT.md) §13.
- **`gc --yes` works again after a save has repaired a damaged object.** The damaged copy
  can be in a pack with something to collect; the collection refused then, each time, while
  `verify` said intact. It takes the good copy now, as does the merge of small packs.
- **A save reads the journal once, not twice.** With 10,000 saves in a store, a save of one
  changed line takes a third less time and half the memory.
- **The store is kept out of Git's reach** (HAZARDS H204). `ckpt init` in a Git
  repository left `.checkpoints/` untracked and not ignored: `git clean -fd` deleted
  every checkpoint, and `git add -A` staged what ckpt had saved, `.env` files included.
  `init` now adds the store to the repository's local `info/exclude`; `save` and
  `ws new` do it for an older store, and say so once. A store that Git already tracks is
  named with the command that takes it out of the index. `git clean -fdx` still deletes
  the store. See [docs/CLI.md](docs/CLI.md#the-store-and-git).
- **A load of a workspace's saves no longer turns the project's rules off.** While a
  workspace's head was the current one, `ws save` and `ws reclaim` did not find the project's
  `.ckptignore` and detected no build output, so every other workspace was saved with its
  `target/` and with what the project excludes. The project's own head is asked now: the
  current one, or `main` while that is a workspace's or a safety head.
- **Commands in a workspace name it instead of `ckpt init`.** `save`, `log`, `diff`,
  `show`, `take` and the rest, run in a workspace beside its project, said "no store
  found, run `ckpt init`", and that made a second store inside the workspace. They
  refuse `cli/workspace-tree` (`save`: `save/workspace-tree`) with the workspace's name and
  the command to use. `ckpt init` in a workspace refuses too, unless `--store` says
  where the store goes.
- **`gc` no longer deletes the saves of a workspace whose tree was not deleted** (HAZARDS
  H218). A reclaim that stopped just before its first delete had already marked the head as
  the rescue of a reclaimed workspace, and `ckpt gc --yes` closed it 30 days later: also when
  the workspace was `held` in the trash area, or `ready` again after `--move-back`. The mark
  is now set when the delete begins, and `gc` asks the workspace's record whether the tree is
  gone, so a mark that an older ckpt left closes nothing. Nor does it close the head of a
  `damaged` reclaim any more: what is left of that rescue is for a person to look at. The 30 days begin when the reclaim
  is through, also for one that was stopped and went on later.
- **`ckpt ws new --recycle` leaves alone a workspace whose head something else needs.** It
  refuses `ws/busy` while a `ckpt protect` or a reclaim has the workspace, which could move
  its head after the recycle had proven it, and when a `ws save` did move it; and `ws/interrupted-restore-present` where a
  killed `ckpt load` of that head can still go on. Without `--recycle`, `ws new` makes a new
  tree then.
- **Older files are not stored over newer ones.** Of a run of `ckpt protect` and a `ckpt ws
  save` at the same time, the one that had read its files first could be the last to store
  them, also as the rescue of a `ckpt ws reclaim`. It reads them again now. A `ws save` that
  a reclaim or recycle overtook saves nothing: it could move the head off the rescue.
- **`ckpt undo` and `redo` do not make the head of a workspace again that `gc` closed.** They
  say that it is gone, and the `ckpt fork` that brings the saves back while they are there.
- **`ckpt ws restore` names the command that works** for a stale reclaim that was stopped in
  its delete: it named `--move-back`, which refuses then.
- **`ckpt undo` says that it changes no files.** After a `load` it printed "undone" and
  left the loaded files in place. It now says so (`files_changed` in `--json`, for `redo`
  too), and names the `ckpt restore-files` command that brings back the files from
  before the load without moving the current head (`before_load`). `load` records its
  copy of those files in its journal row for this (`files_before`).
- **Damage in the history no longer stops saves** (HAZARDS H210, H211). One damaged old
  record, or one damaged line in `journal.jsonl`, made every later `ckpt save` refuse.
  Now the save is made and the damage is shown: by `verify`, `log`, `heads`, `journal`,
  and a notice on each command that adds to a damaged journal. Nothing is taken out of
  the journal, `undo` does not go back past the damaged line, and `gc` still refuses,
  now before it closes old safety heads.
  If the current checkpoint itself is damaged, `save` still refuses, and prints the
  commands that save the files and keep the older history. See
  [docs/CLI.md](docs/CLI.md#ckpt-save).
- **`ckpt save` and `ckpt heads` do not slow down with the history and the heads**: a
  save no longer reads all older records, and `heads` reads each file list once, not
  once per head (20,000 files, 13 saves, 10 heads: 6.8 s to 1.0 s, same numbers).
  `ckpt log` uses less time and memory on large trees.
- **`ckpt protect --auto` does a run every 2 minutes** (HAZARDS H220), with a systemd timer of
  your account for the project. It is off until you ask for it, shows the two files that it
  writes, and `ckpt protect off` stops it and deletes them. `ckpt protect status` says first
  whether anything runs by itself, going by when a full run last ended that saved something.
- **A restore whose checkpoint is collected just before it begins changes nothing.** With a
  `ckpt gc --yes` between the plan and the start, `restore-files` and `take` of a checkpoint
  that nothing kept any more stopped part way: files were deleted, and what was to be written
  was gone. It is refused `restore/source-unreadable` first now. So is every restore of a
  checkpoint of which the store has lost a file, also one that would not change.
- **A restore waits for a save instead of failing.** `load`, `restore-files` and `take` were
  refused `restore/another-restore-running` when a save of the same store was at work just
  then. They wait up to 10 seconds for it, or as long as `--lock-timeout` says if that is
  shorter. While another restore runs they are refused at once, as before.
- **`core.autocrlf=true` is judged path by path** (HAZARDS H145, W61), as Git does: it
  converts only a path whose own attributes leave its line endings undecided. A
  project that pins every path (`* text=auto eol=lf`, `binary`, `-text`,
  `crlf=input`) keeps the fast path of `ws new` and can be recycled into on a
  default Git for Windows install, whose system configuration has
  `core.autocrlf=true`. One path its attributes leave out, or no attributes at all,
  is Git's to write, as before (`ws/recycle-git-path`, or the slow path of `ws new`).
  Which paths those are is Git's own answer (`git ls-files --eol`), so `text=unset`
  is not taken for `-text`. A `core.autocrlf` value this check does not spell (`2`)
  and a filter driver named `set`, `unset` or `unspecified` are Git's to write too.
- **Windows: `ckpt ws run` runs** (HAZARDS W63-W66). The command, and everything it
  starts, is in a job object that `ckpt ws run` holds: the workspace is in session
  while it runs, and when it ends, however it ends, Windows ends what is left. What
  the command leaves running is ended when it returns, and named; `--wait` (Windows
  only) waits for it instead. Ctrl-C is the command's. A `.bat` or `.cmd` is refused
  (run it through `cmd /c` yourself), and a program is never taken from the tree for a
  bare name (nor from a relative folder of `PATH`). A session recorded in an earlier
  boot of this machine is not read as ended: a plain `ws release` clears it on your
  say-so (`--undo` clears only a session shown to have ended in this boot, never an
  earlier boot's or one whose end cannot be told). A record with a Windows session is
  written with schema 3, so ckpt 0.1.1 and older leave it alone. See
  [docs/CLI.md](docs/CLI.md#ws-run-on-windows).
- **An ordinary `ws reclaim` refuses a workspace whose `ws run` session runs**
  (`ws/session-active`) **or cannot be told ended** (`ws/cannot-tell`, exit 3), on
  every system, also when nothing of the run holds a file of the tree, and looks
  again under the store lock before it writes. So a `ws run` command can no longer
  reclaim its own workspace: it must exit first.
- **`ws list`, `ws reclaim --stale` and the refusals say `running in <unit>`** where
  only the runner was asked (before a Linux scope exists, and on Windows), instead of
  `1 process(es)`. **The end of a session that `ws release --undo` kept says "it is
  kept"**, not "released".
- **Windows: `ckpt ws new --recycle` and `--recycle-from` run**, and `--continue` and
  `--abandon` of a recycle that stopped (HAZARDS W58-W62). The tree of a released
  workspace becomes the next one's, with its build output, after its files are saved.
  A tree that a program has open, works in or runs from is not taken. A commit whose
  files Git for Windows converts (`core.autocrlf=true`, its default) is not recycled
  into: `--recycle` makes a fresh workspace and says why. What else differs from Linux,
  and when recycling pays off, is in
  [docs/CLI.md](docs/CLI.md#ws-new---recycle-on-windows).
- **Windows: a workspace that was recycled comes back** with `ws restore` and `--to`
  a new folder.
- **A recycled workspace starts with the Git state of a fresh one** (HAZARDS H205).
  The previous agent's `git config --worktree` settings (an identity,
  `core.hooksPath`), `refs/worktree/*`, sparse checkout and leftover commit
  message no longer reach the next agent; a note names the settings that are
  dropped. Anything else in the worktree's Git directory that a new worktree does
  not have, such as a submodule's repository, refuses the recycle and is named
  (`ws/recycle-git-entry`), and so does a ref of the worktree's own that alone
  names a commit (`ws/worktree-ref-commits`). `ws new` on its own then makes a
  fresh workspace.
- **`ws reclaim` refuses a linked worktree whose own ref alone names a commit**
  (`refs/worktree/*`, `refs/bisect/*`, `refs/rewritten/*`:
  `ws/worktree-ref-commits`). It went with the worktree, without a word.
- **`ws new` on its own reuses only build output that is checked again**: what a
  `.ckptignore` names, and Cargo's `target/`. A released tree with other detected
  output (`node_modules/`, a CMake build, a Python environment, .NET) is left alone
  (`ws/recycle-ask-first`); the `route` line says that `--recycle` would reuse it.
- **The estimate of `ws new` counts what must be saved first**: 6 GiB of git-ignored
  data was estimated at a second and took 83. `estimate.rescue_bytes` in `--json`.
- **A process that cannot be inspected and is over soon** (`sudo`, `apport`,
  `sshd-session`) no longer makes a recycle or a stale reclaim refuse with
  `ws/cannot-tell`: ckpt looks again for up to two seconds. One that stays still does.
  `--continue` of a recycle looks before it saves anything, too.
- **`ws new --recycle` is faster**: about 10% on Linux (15–19% on large trees) and
  6–15% on Windows. Its durability barriers run in parallel, the
  rescue and the last records take fewer store-lock rounds, no pass over the tree
  is made twice, and it runs fewer git commands. Every check stays where it was.
  - The `time` line's `total` now counts the plan (it used to start after it), and
    `plan.candidates` says it includes `plan`.
  - `--json` reports the barriers the recycle issued (`barriers`).
  - On Linux the carried build output is looked at by name, so its size is not
    measured (`carried.bytes` is `null`).
- **Git worktrees inside the project are left alone** (HAZARDS H208). `save` no longer
  stores the files of a worktree such as `.claude/worktrees/x`, and says how many it
  left out; save each on its own with `ckpt ws adopt` and `ckpt ws save`. `load`,
  `restore-files`, `take` and `diff` do not read, write or delete there, also when an
  older checkpoint holds files of one, and say what they left alone. `ws status` does
  not call a workspace saved while there is one in it.
- **`--yes` is enough to delete files that no checkpoint held**: the rescue saves them
  first. `--confirm-unusual` is still asked for when a restore deletes more than 100
  files or 50 MiB, more than 10 files that are over half of the tree, unsaved files in
  another project's directory, or something it cannot judge.
- **`load`, `restore-files`, `take` and `diff` do not look into what the checkpoint's
  ignore rules cover.** An unreadable directory or an odd name there no longer stops
  them, and gigabytes of build output are no longer read. `protected_by_ignore` and
  `ignored_at_capture` now count an ignored directory as one path.
- **`load`, `restore-files` and `take` also leave alone what today's `.ckptignore`
  names** (HAZARDS H209), so loading a checkpoint from before `.env` was ignored no
  longer deletes it. The plan says how many paths that are. Where the checkpoint has a
  file at such a path, it is rescued and replaced only with `--confirm-unusual`. A
  `.ckptignore` that cannot be read stops the restore before it changes anything. If
  such a restore is stopped half way, ckpt 0.1.1 and older refuse to finish it or undo
  it (its record has a new type); use this version or a newer one.
- **Files whose mode alone changes are announced**, in the plan, on the receipt and in
  `--json` (`mode_changes`, `mode_change_count`), for `restore-files` as well.
- **`materialize` keeps setuid and setgid**: the mode is set after the content.
- **A file that somebody put into the hidden folder of a stopped recycle, or changed
  there, is no longer deleted** (HAZARDS H201, every system). `ws new --continue`
  refuses (`ws/recycle-staging-changed`) while it would have to write that folder
  again; once the old files were cleared, it finishes and leaves yours where they are.
  `--abandon` leaves the folder whole. Both name it. Until now both removed it with
  everything in it. A staged file that is also a file elsewhere, by a hard link, is not
  placed any more.
- **What a recycle writes is never older than the build output it keeps** (H154, every
  system): not after a build that ended while the recycle prepared its files, nor after
  one that somebody ran while it was stopped. A build tool that goes by times could
  take such a file for unchanged.
- **Removed: `ckpt restore` and sealed environment values.** `ckpt restore`
  re-applied environment values sealed into a checkpoint, but no command ever saved
  any, so only a store from the old JavaScript version can hold them. They can no
  longer be opened: `ckpt restore`, `--key-file`, `--scopes`, `--lanes`,
  `CHECKPOINT_ENV_KEY` and `CHECKPOINT_NO_LEGACY_KEYS` are gone. For files, use
  `ckpt load`, `ckpt take` or `ckpt restore-files`. Such a store still opens, the
  files in it come back as before, `gc` deletes nothing of a checkpoint it keeps, and
  `verify` says once per checkpoint that it holds sealed values it does not read
  (`cannot-tell`, exit 3). ckpt 0.1.1 is the last version that opens them.
  The JSON keys that described such a capture are gone too: `capture` in `show`, and
  `capture_notices` in an unconfirmed `load`, `fork` or `overwrite`.
- **`ws new --abandon` of a recycle that was stopped itself** is finished by the next
  one, which locks the worktree and says what is left. It said that the recycle never
  began.
- **`ws new --recycle` of a commit that Git has to check out** lists the released
  workspaces it did not take, and `warm_build_lost` is `true` when there are any.
- **`ckpt ws forget`**: a copy of a project can drop its records of the first
  project's workspaces (every system). `ckpt ws forget <name|id>` drops one,
  `--all-foreign` all of them; both only show it unless `--yes`. Only the record in
  this store goes. The tree, its branch, the trash and the first project are not
  touched, and what this store has saved of the workspace stays, with the command
  that gets the files. A project's own workspaces are refused, also after it was
  moved. The `ws/other-store` refusal and `ws list` name the command.
- `save` and `ws` commands no longer write `cache/stat-*.bin` into the store. Nothing read
  the content of files from it, and saves are no slower without it. A file that is
  still there is ignored; you may delete it.
- **More commands in messages can be pasted as they are** (Linux and macOS, as on
  Windows). Those that `ws reclaim`, `ws save`, `ws release`, `ws list` and others
  print had the bare name of the workspace or the head, so one with a space or a
  quote in it did not work, and they left out a `--store` that the command was given.
- **`gc` keeps the head that an interrupted `load` is loading.** When that head was an old
  safety head, `gc --yes` could close it, and `load --continue` then refused
  (`restore/target-moved`). Its files were never collected. A restore record whose
  `target_head` is damaged stops `gc`, as its other fields do.
- **`gc --yes` does not run beside a restore** (HAZARDS R8). A `load`, `take` or
  `restore-files` that had begun and not yet written its record was not seen: `gc` could
  close the old safety head that it was loading and collect its files, and it stopped half
  way. `gc` now refuses while one runs (`restore/another-restore-running`), and a restore
  while `gc` does.

## 0.1.1

Update if you use workspaces (`ckpt ws`). 0.1.0 can delete a workspace's folder
when `ckpt ws reclaim` is run in a copy of its project: the first entry below. On
Windows, workspaces can now be adopted, saved, reclaimed, restored and cleaned up
when stale, and a stopped `ws new` can be finished. `ws new --recycle` and `ws run`
do not run there yet.

- **Data loss fixed: in a copy of a project, ckpt acted on the first project's
  workspaces** (HAZARDS H199, every system; in 0.1.0). Records have absolute paths,
  so after `cp -a proj copy` a `ckpt ws reclaim` in the copy deleted the workspace
  of `proj`, with the only rescue in the copy. `ws reclaim --stale`, `ws restore`,
  `ws new --recycle`, `--continue` and `--abandon`, `--move-back` and `ws run` acted
  on it too. Now such a command refuses `ws/other-store`, changes nothing and names
  the project to go to. A project that was moved keeps its workspaces. Where the
  other project cannot be looked at, its disk not attached say, what deletes refuses
  `ws/cannot-tell`, until `ws adopt` of the workspace's folder says that it is this
  project's (also while it is being reclaimed or restored, `"action": "claimed"`).
  `ws status` and `ws list --status` work in a project that was moved, and so does
  `ckpt ws` inside its workspaces after the next command that writes their record.
  `ws list --json` has `other_store`, and records have an optional
  `store` that 0.1.0 ignores. With 0.1.0, do not run `ws reclaim` or `ws restore`
  in a copy of a project.
- **`ws adopt` takes no workspace from another project** (H199, Linux and macOS;
  Windows did not). It wrote its own marker over the other's. Where that project's
  store cannot be looked at now, it refuses `ws/cannot-tell` (every system).
- **A reclaim that stopped is not finished as done when its trash area cannot be
  looked into** (H200, Linux), and `ws reclaim --stale` says so (exit 3).
- **Windows: `ckpt ws new --continue`, `--abandon` and `--sync` run** (HAZARDS
  W54-W57). A `ws new` that stopped is finished as the same workspace, or let go of,
  at every step it can stop at. Before anything in the hidden folder of the run is
  removed or built again it is compared with the commit: files that somebody put or
  changed there are kept and named. `--abandon` ends a run also when its hidden
  folder or its target cannot be read any more; it keeps the branch, as on Linux,
  and prints the command that removes it. `--sync` flushes every file, folder, ref
  and record, and refuses where Windows cannot flush one.
- **Windows: a plain `ws new` says which folder Windows did not flush** to the disk
  after the tree was placed (it needs the right to add files to it). That was
  dropped.
- **`ws new --sync` says `synced` also when Git did the checkout** (every system).
  The tree was synced, but the output and `synced` in `--json` said no. A run that
  an older ckpt began without recording whether it synced, and that is continued
  with `--sync`, is no longer called synced: a note says that it cannot be told.
- **A copy of a project leaves the first project's unfinished `ws new` alone**
  (Linux, H198). `ckpt ws new <name> --abandon` in the copy undid the first
  project's run, and `--continue` finished it there. `--continue` refuses
  `ws/new-resume-changed` now, and `--abandon` drops only the copy's record. A
  project that was moved can let go of its run.
- **Files that somebody put or changed in the hidden folder of a stopped `ws new`
  are kept** (Linux, H165), as on Windows. They were built over or deleted.
  `--continue` refuses `ws/new-staging-changed` when it would have to build the tree
  again, and `--abandon` leaves the folder whole. Nothing is placed from a folder
  that others can write in by then.
- **What is put in the folder of a submodule of a stopped `ws new` is kept**, too
  (every system, H165), and so is a file that somebody cut short when `--abandon`
  was itself killed and run again. Both were deleted.
- **A stopped `ws new` of a commit with names that are not UTF-8 ends** (Linux):
  `--abandon` failed half way through removing it.
- **`ws new --abandon` ends a run while Git refuses the repository** of a linked
  worktree or of a separate Git directory: its settings are broken, or it is
  another account's.
- **`ws new` prints its commands quoted, with the `--store` it was given** (Linux).
- **`ws new` prints no `rm -rf` for a hidden folder any more** (Linux, H197), as on
  Windows. `--abandon` removes what it can prove to be ckpt's, so what is left can be
  somebody's: it is named, with the reason, and whether it goes is yours to decide.
- **`ws new --continue --sync` refuses a run that began without `--sync`** (Linux:
  `ws/new-sync-not-begun`). It went on without.
- **`ws new --abandon` prints the command that removes the branch it keeps**, and is
  no longer stopped by a file in the place of the private registration (Linux).
- **`ws new` tells a target that cannot be read from an empty place** (Linux).
  `--continue` refuses `ws/cannot-tell` where it said that something else is there,
  and `--abandon` ends a run whose hidden folder or target cannot be read, which it
  refused before. It leaves that as it is and names it.
- **Windows: the commands that finish or undo a `ws new` are named** also when an
  older, reclaimed workspace had the same name.
- **Windows: printed commands hold for every path**: `icacls` and `fsutil` in the
  refusals of a folder, and `ckpt ws verify` and `ckpt ws status` in `ws list`, `ws
  status` and `ws verify`, are quoted for PowerShell and name the store.
- **Windows: `ckpt ws restore` runs** (HAZARDS W51-W53). It brings a reclaimed
  workspace back, with its Git branch and registration, or finishes (`--yes`) or
  lets go of (`--abandon`) a restore that stopped. Nothing at the target is
  replaced, not even an empty folder. The tree goes only where `ws new` would make
  one, is private from its first moment, and is what the checkpoint holds: a
  rescue from Linux with symbolic links, or with names that Windows cannot have or
  tell apart, is refused before anything is written. `ws reclaim` now names `ws
  restore` as the way back.
- **A `ws restore` that stopped can always be finished or let go of** (HAZARDS
  H193, every system):
  - `--abandon` no longer fails for good when the repository was moved or deleted
    meanwhile, or when a file or a link is in the place of the restore's container.
  - `--abandon` prints what it finished, kept and left, and has it in `--json`
    (`notes`, `kept`, `leftovers`); it was only in the record. A container that can
    hold files of yours is under `kept`, no longer named with `rm -rf`.
  - A restore that fell back to plain files and was killed, or one that placed plain
    files and is run again when Git could attach them, is finished as plain files.
    Both were taken for somebody else's tree.
- **`ws restore` looks at the folder of its target again** before it publishes the
  Git registration and right before it places the tree (H193, every system). When
  that folder was moved and a link left in its place meanwhile, it stops with
  `ws/restore-parent-moved`; it registered the tree under the link's path.
- **A branch that moves while `ws restore`, or `ws new` with an existing branch, is
  at work stops it** (`ws/restore-branch-moved`, `ws/new-branch-moved`; H193, every
  system). The worktree was attached to the commit that the branch had left.
- **`ws restore` into an empty folder does what its plan says** (HAZARDS H194,
  Linux). With a Git worktree it stopped after it had registered the worktree
  (`ws/restore-placing-blocked`). The tree now takes the folder's place in one
  step, only if it is still empty; one that was filled or made meanwhile stays.
- **A restore begun again with another `--to`, and stopped again, is no longer
  stuck** (H195, Linux). Both `--yes` and `--abandon` refused it. While a Git
  registration is under way, another `--to` is refused before the record changes
  (`ws/restore-path-differs`). What an earlier restore left beside the target is
  never taken for this one's.
- **`ws restore` brings an untracked `.git.ckpt-new` back** (H196, Linux). ckpt used
  that name itself, and the file was silently missing.
- **`rm -rf` is printed only for a container that ckpt can see is its own and holds
  nothing else** (H197), by `ws restore`. It was printed for one that
  could not be read, that had been opened to others, or that somebody had put files
  in. Such a one is kept and named, and no longer keeps `--abandon` from letting go.
  The command is told with "look first" for every container that is left. On Linux
  no tree is placed from a container that others can write in by then.
- **Commands that `ws restore` prints can be pasted on Linux, too**: quoted, with the
  options that were given, and with the workspace's id where its name may be
  another's by now.
- **A killed `ws restore --files-only` is finished without asking Git**, which could
  refuse it.
- **The plan of a refused restore says what is at the target** (every system): "does
  not exist: it will be created" stood above the refusal. `target_state` has two new
  words, `taken` and `unknown`.
- **`ws list` no longer calls a restored workspace POSSIBLY TORN** for what `ws new`
  had not flushed (every system): the restore wrote the tree anew and flushed it.
- **Windows: commands that name a workspace with a `"` in its name, or a path with a
  backtick, can be pasted** in more places (`ws reclaim`, `ws adopt`, `ws new`).
- **Windows: `ckpt ws adopt` and `ckpt ws save` run** (HAZARDS W47-W50). `ws
  adopt` makes a folder that ckpt did not make (a `git worktree add`, a clone, a
  plain folder) a workspace. A reclaim may delete that folder later, so it first
  looks at every entry and refuses what a reclaim must not touch or could not
  remove: the project, a home folder, a drive, a folder that holds a store or
  another workspace, a submodule, Windows's own folders, entries of another
  account, a synced or network folder, a link. A refusal changes nothing. One folder is one workspace by whatever path it
  is named. `ws save` saves a workspace onto its own head; `ckpt save` of its
  folder refuses and prints that command.
- **`ckpt save` no longer puts a folder inside a workspace onto the project's
  head** (HAZARDS H64, every system). `ckpt save --root <workspace>/sub --store
  <store>` saved the subfolder as if it were the project; only the workspace's
  own top was recognised. It now refuses `save/workspace-tree`. And a folder at
  the old path of a workspace that was reclaimed is no longer taken for that
  workspace: it can be saved.
- **`ws adopt` does not write one workspace's marker over another's** (HAZARDS
  H190, every system). When the tree of a workspace had been moved or copied to
  the path of another one, the other's marker went over it, and a reclaim of the
  other then took its files. It now refuses `ws/marker-of-another` and says how to
  go on.
- **`ws adopt` does not widen a workspace to the folder it is in** (HAZARDS
  H191, every system). With the marker moved or copied one folder up and lost in
  the workspace itself, adopting the outer folder made all of it the workspace,
  and a reclaim would have deleted all of it. It now refuses
  `ws/contains-workspace` and says how to go on.
- **`ws adopt` does not make two workspaces of one folder** (HAZARDS H192, Linux
  and macOS; Windows did not). When a folder above a workspace had been moved and
  a symbolic link left in its place, adopting the workspace by its new path
  registered it a second time and took the marker from the first. It is now the
  same workspace, with its new path.
- **`ws adopt` of a tree that a stale reclaim began to take** names the commands
  that go on with that (`ws reclaim --stale --yes`, `--move-back`). On Linux it
  named `ws reclaim <name> --yes`, which refuses.
- **Windows: the project is found whatever the letter case of `.checkpoints`** in
  `--store`, by `ws new` and `ws adopt` too.
- **Windows: the command that is printed to remove an empty folder cannot remove
  anything else.** `Remove-Item` asks about a folder that is not empty any more,
  and Enter means yes.
- **Windows: a workspace name with a `"` is refused** (`ws/bad-name`), since Windows
  PowerShell 5.1 does not pass one on as it is written. A workspace that has such a
  name already is named by its id in the commands that ckpt prints.
- **Windows: `ckpt ws new` says that the new workspace is private** to you and
  the system, with the command that lets another account read it (`access` in
  `--json`).
- **`ws reclaim` says in its plan that the project was never saved**
  (`ws/no-project-head`), as do the reports and dry runs of `--stale`. They
  said that the workspace would go, and `--yes` then refused.
- **A purge while the disk is not mounted no longer holds the workspace**
  (HAZARDS H188). The empty folder that a disk is mounted on read as "the tree
  is gone"; now a purge and `--move-back` answer `ws/cannot-tell`, and change
  nothing. A disk that Linux only gave another number at a restart is still
  recognised.
- **A lock that a killed `--move-back` left on a Git worktree no longer stops the
  next stale reclaim** of that workspace (H114).
- **A workspace name that reads as a flag is refused** (`--foo`, `-m`:
  `ws/bad-name`, H189). No command could name such a workspace.
- **Windows: `ckpt ws reclaim --stale` and `--move-back` run** (HAZARDS
  W43-W46), with every flag they have on Linux (`--sudo-scan` is taken and does
  nothing). A stale run leaves alone every workspace it is not sure of, and
  says why. Two rules are Windows's own. File times can be set back there, so a
  workspace counts as idle only once the volume's change journal shows it,
  since an earlier look that ckpt wrote down (`ws new`, `ws release`, each
  `--stale --yes`): the first run on an existing store answers
  `stale/age-unproven` and a run after `--idle` can tell. And a workspace with
  named data streams, which no checkpoint holds, is never taken
  (`ws/named-streams`).
- **A `ckpt ws reclaim --move-back` that was killed is finished by the next
  one**, on every system (HAZARDS H187). The tree was back at its path, but Linux
  refused to set its record, and once another workspace's purge had removed the
  empty `.ckpt-trash` nothing could be done with it. The tree at the path must
  be the recorded one, by its number and its marker, with no link on the way.
- **Windows: reading who owns a file cannot hang ckpt.** A program with a batch
  lease on the file was waited for without a limit.
- **Windows: `ckpt ws reclaim <workspace>` runs**, with `--dry-run`, `--yes`
  and `--keep-branch`: it saves the workspace's files, checks the save, and
  deletes the folder and its Git worktree registration (HAZARDS W39-W42). It
  refuses a tree that a program uses, naming the program (`ws/in-use`), and
  refuses in the plan, with the tree whole, whatever Windows would stop on half
  way. The plan says how many files carry named data streams, which are not
  saved; ones added after the plan refuse (`ws/streams-changed`). The files
  come back with `ckpt restore-files`, as the output spells out.
- **Windows: a program that never answers cannot hang ckpt** (W41). Deleting or
  replacing a file that another program asked to be told about, and whose
  program is stuck, now refuses after 40 seconds instead of waiting for ever,
  and one command spends 120 seconds at most on such waits that ran out,
  however many files there are. `restore/files-blocked` names each such file
  (`why`: `no-answer`).
- **Windows: printed commands are quoted for PowerShell.** A command that ckpt
  prints to be pasted took a path with an apostrophe (`C:\Users\O'Brien`) apart.
  Do not paste them into `cmd.exe`, which ignores the quotes.
- **Windows: a path with a `"` in it is refused** (`cli/usage`). Windows
  PowerShell 5.1 makes one of `--root='C:\a b\'`, and the options after it
  became part of the path.
- **`ws new` refuses when a Git worktree registration cannot be read**
  (`ws/cannot-tell`, exit 3): its file is there, and permissions or a program
  that holds it keep ckpt out. It was taken for no registration, and the path
  could be registered twice.
- **Windows: a session recorded on Linux is reported as unknown** by `ws list`
  and `ws release --undo`, as on macOS, and no `systemctl` is looked for.
- **Windows: `ws new` builds the tree in private staging** (HAZARDS W28). The
  staging folder is owned by you and open to you and the system only from the
  moment it is created, whatever the parent folder lets others do; the placed
  workspace has the same access list. A staging folder whose access list was
  changed since is reported, not placed from or emptied
  (`fs/private-dir-changed`). CLI.md says how to let another account read a
  workspace.
- **Windows: directories are flushed on NTFS** (W13). A store write now flushes
  the folders it renames into (`dir_synced` is `true` on NTFS); `save`
  measured no slower.
- **Workspace removals are safer on Windows** (groundwork for `ws reclaim`;
  today the cleanup of a failed `ws new`). Read-only files and folders are
  deleted; a file another program has open or mapped for writing is kept;
  cloud placeholders and other reparse points that are not links, a
  case-sensitive folder, a tree in a sync client's folder or off a local NTFS
  volume are refused (`fs/reparse-point-refused`,
  `fs/case-sensitive-directory`, `fs/cloud-sync-root`,
  `fs/unsupported-volume`, `fs/delete-semantics-unavailable`). On every
  platform, names such as `CON` or `trail.` under an ignored folder are deleted
  instead of stopping the removal (W34-W38).

- **Quieter everyday output** (from dogfooding). `ws list` hides reclaimed and
  recycled workspaces behind a one-line count; `--all` lists them, and
  `--json` still lists every record. `ws reclaim` with nothing ignored says
  "nothing unsaved" instead of "0 files, 0 B NOT saved". The reclaim safety
  warning is one line naming what to do (stop writers first), what is not
  proven, and where H76 and H101 are documented. The JSON `safety` object
  keeps every field and value except `safety.warning`, which carries the new
  text.
- **`ckpt --version` names the commit for local builds too**: a build from a
  git checkout of this repository records its short commit, with `+dirty`
  when a source the binary is built from (manifests, `crates/*/src`) differs. A build without git records none, as before.
- **Unknown flags get a suggestion** when one of the command's own flags is
  close (`ws new --base` suggests `--rev`, `--revv` suggests `--rev`). A flag
  that confirms, overrides a safety check or widens what a command acts on
  (`--yes`, `--force`, `--abort`, ...) is never suggested.

- **Faster `ws new` on large trees:** without `--threads`, a large tree gets
  more writers (one per 64 MiB of content, up to 32 and the core count), and
  on Linux the filesystem journal commits the new files as they are written,
  so the syncs after the tree no longer wait for all of them at once.
- **`ws new` keeps the fast path in repositories that borrow objects**
  through `objects/info/alternates` (`git clone --shared`, `--reference`)
  instead of falling back to a Git checkout.
- **Recycling on a machine people log into** (issue #104). When the holder
  scan cannot inspect some of your processes (`systemd --user`, `ssh-agent`,
  `sshd-session` are not dumpable), `ws new --recycle` still makes a fresh
  workspace, but now says the warm build was lost, names the processes, and
  lists what to run: `ckpt ws setup-holder-scan` when the helper is not
  usable yet, then the recycle with `--sudo-scan` (`recycle.warm_build_lost`,
  `recycle.next` and `considered[].uninspectable` in `--json`;
  `details.uninspectable` and `details.next` on `ws/recycle-none` and on the
  `ws/cannot-tell` of `--recycle-from` and `--continue`). With `--sudo-scan`
  on and the helper unusable, the output says why and names the setup
  command. `ws reclaim --stale` gives the same advice and a top-level `next`,
  including for a quarantine or purge the processes stopped.
- **`CKPT_SUDO_SCAN=1`** makes `--sudo-scan` the default for recycle and
  stale reclaim (and `--continue` of a recycle), for a user who has set up
  the helper. Any other value than `1`, `0` or empty is refused by those
  verbs; the flag wins over it. sudo is still never run without the flag or
  the variable.
- **`ws setup-holder-scan`** prints each check it makes (helper installed,
  owned by root, listed by `sudo -n -l`, runs without a password) and which
  one is missing.
- **`ws reclaim` of a linked worktree** no longer counts the main
  repository's stashes: `vcs.stashes` is 0 there, since reclaiming the
  worktree leaves them where they are.
- **Windows: bind links are never crossed.** A bind link (Windows 11 24H2,
  administrators only) inside a project or store is treated as a mount
  point: `save` skips it and says so, a restore that would write or delete
  through it refuses `fs/mount-boundary` before changing anything, `gc` no
  longer removes the file behind a stale staging name that is one, and
  `ws status` does not count its bytes. Before, `save` captured the files
  behind it, `take` overwrote and deleted them, and `gc` deleted one. ckpt
  now refuses `fs/mount-guard-unavailable` on a Windows volume that cannot
  list an entry's names or gives no file ids (FAT, exFAT, some network
  shares), or has 128-bit file ids (ReFS); NTFS is the supported filesystem.
- **Windows: removing a junction as a link.** The unlink used by `ws new`'s
  cleanup of a failed run could not remove a directory junction or directory
  symbolic link; it now removes it as a link and never what it points at. A
  real directory, or a cloud-files placeholder directory, is still refused.
- **Windows: `ws new` checks the parent folder's permissions**
  (`ws/new-parent-unsafe`), as it already did on Linux.
- **Windows: `ws status` measures ignored folders through open handles**, so
  a folder whose name ends with a dot (which Windows path calls cannot open)
  is counted instead of reported unreadable.
- **Windows: `ws new` flushes the Git registration folders it writes.** The
  flush was skipped, because the plain open used cannot open a folder there.

## 0.1.0

The first release. Linux is the main platform. Windows (NTFS) and macOS
(APFS, 15 or later) are experimental and run a subset of the commands; see
[docs/CAPABILITIES.md](docs/CAPABILITIES.md). Until 1.0, the on-disk format
and the command line may change between versions.

- **Save points** of a whole project directory, stored by SHA-256: `init`,
  `save`, `log`, `diff`, `load`, `take`, `restore-files`, `undo`, `gc`. Every
  command that overwrites or deletes files saves them first.
- **Integrity checks** that answer intact, damaged or cannot tell: `verify`
  and `prove`.
- **Recovery without `ckpt`:** the separate `checkpoint-recover` binary
  extracts files from a store.
- **Agent workspaces** (experimental): `ws new`, `ws release`, `ws reclaim`,
  `ws restore` and `ws new --recycle` on Linux; a subset on Windows and macOS.
  Cleaning up a finished workspace saves and verifies its unsaved files first.
- **Release builds** for Linux (x86-64, Arm), macOS (Apple silicon, Intel) and
  Windows (x86-64), with one-command installers. The binaries are not
  code-signed yet. `ckpt --version` names the build.

Known limitations are in [docs/HAZARDS.md](docs/HAZARDS.md).
