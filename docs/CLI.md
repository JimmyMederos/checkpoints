# The `ckpt` command line: exit codes and machine output

This page is the contract for scripts and agents that drive `ckpt`. `ckpt
--help` lists the verbs; this page says what comes back.

`ckpt --version` (or `ckpt version`) prints `ckpt <version> (<commit>, <os>
<arch>)`, or `ckpt <version> (<os> <arch>)` for a build that recorded no
commit, and exits 0, with no store needed. With `--json` it prints
`version`, `os`, `arch`, `features` and `commit`, where `commit` is `null` for a build
that did not record one. Release builds record it. A build from a git
checkout of this repository records the checkout's short commit, followed by
`+dirty` when a source the binary is built from (the manifests, or a crate's
`src`, `Cargo.toml` or `build.rs`) differs from it; a doc-only edit does not
mark it. A build without git, or from a copy inside another repository (a
source tarball, `cargo vendor`), records none. Setting `CKPT_BUILD_COMMIT` at
build time overrides both (empty records none).

For optional Linux operations, check the `features` array before constructing
a command. Each name identifies supported syntax. For example,
`cleanup.recommend.only` means this binary understands `cleanup recommend
--only`. The other cleanup names are `cleanup.recommend`,
`cleanup.recommend.drive`, `cleanup.recommend.estimate`, `cleanup.review`
and `cleanup.space`. Agent and recovery names are `action.run`,
`agent.run.record`, `agent.handoff.path`, `builds.plan` and `find.pick`.
Treat a missing array or name as unavailable and ignore unknown names.
An empty array on other platforms says nothing about core store operations.
Always check the live inspection results and obtain any required approval.

## Experimental Linux action workflow

[`ckpt action`](ACTIONS.md) records paired working-file saves outside a
project and provides separate recovery, scoped undo and redo. The guide
covers the JSON contract, command exit status and optional agent hook.
These commands have separate storage from ordinary project saves.

## Exit codes

| Code | Meaning | Examples |
|---|---|---|
| 0 | ok | the verb did what it was asked; `verify` INTACT; `prove` PROVED |
| 1 | refused | a typed refusal (`head/missing`, `cli/no-project`, `ws/reclaim-needs-yes`, ...); `verify` DAMAGED; `prove` NOT PROVED |
| 2 | usage error | unknown command, unknown flag, a flag with no value, wrong arguments (`cli/usage`) |
| 3 | cannot tell | A check could not determine integrity, or the store, head, or record uses an unsupported schema |
| 4 | store busy | `lock/timeout`: another writer held the store lock for the whole `--lock-timeout` (default 30 s; `0` = do not wait; `CKPT_LOCK_TIMEOUT`). Nothing was changed; run the command again. Retryable, unlike 1. |

A usage error (2) touches nothing. For a `cleanup apply` batch, inspect each
action even on exit 1. Other selections may already be in quarantine, and a
stopped action can leave a store, registration or rescue. For an ordinary
refusal (1), the command stops before its first effect. The destructive verbs rescue
before they delete, and a reclaim that was interrupted says so and is
finished by running it again. Exit
3 means the answer is unknown, not "fine": treat it as a failure to confirm.

If a downstream reader closes stdout or stderr early, `ckpt` keeps the verb's
exit code and stops writing to that stream. A successful `ckpt log | head`
or `ckpt diff | head` still gives `ckpt` exit code 0.

The mapping from a refusal code to an exit code lives in one function,
`checkpoint_cli::refusal::exit_code_for`, and a test keeps the lists below equal
to it.

<!-- exit-codes: 2 -->
Exit 2, a usage error: `cli/usage`, `cli/flag-missing-value`,
`cli/unknown-flag`, `cli/unknown-command`, `cli/argument-not-utf8`.
<!-- /exit-codes -->

<!-- exit-codes: 3 -->
Exit 3 covers `files/mount-table-unreadable`, `store/config-unreadable`,
`verify/store-unreadable`, `verify/unknown-store-schema`, `prove/restore-cannot-tell`, `ws/cannot-tell`, `ws/vcs-unknown`,
`ws/marker-unreadable`, `ws/path-unreadable`, `ws/policy-unreadable`.
<!-- /exit-codes -->

<!-- exit-codes: 4 -->
Exit 4, store busy: `lock/timeout`.
<!-- /exit-codes -->

Every other refusal exits 1.

On Windows `ckpt ws new`, `ws list`, `ws status`, `ws path`,
`ws release`, `ws forget`, `ws verify`, `ws adopt`, `ws save`, `ws restore`,
`ws run` ([below](#ws-run-on-windows)) and
`ws reclaim` (with every flag; `--sudo-scan` does nothing there) run; every other
`ckpt ws ...` command refuses `cli/unsupported-on-windows` (exit 1) before it
looks for a store, takes a lock or reads a tree. A fresh `ws new` there always
checks out with git (the slower
path); what differs when one stopped part way, and for `--sync`, is
[below](#ws-new---continue---abandon-and---sync-on-windows), and so is
[recycling](#ws-new---recycle-on-windows).

On macOS, `init`, `save`, `load`, `restore-files`, the history commands
(`undo`, `redo`, `fork`, `delete`, `overwrite`), `gc` and the reading commands (`heads`,
`log`, `journal`, `show`, `graph`, `diff`, `size-report`, `verify`, `ids`,
`reachability`) run. Workspace support includes `ws status`, `ws list` with
optional `--status` and `--all`, `ws path
<name|id>`, `ws forget` and `ws release <name|id>` with optional `--undo`, a fresh unsynced `ws new`
(no `--sync`, `--recycle`, `--continue` or `--abandon`; it never recycles, and
takes `--fresh`) and `ws verify
<name|id>` (`ws path`, `ws release` and `ws verify` select a workspace only by
its exact name or id on macOS).
Creation needs APFS for the destination, store and Git common directory, and
verification for the workspace and store. A `ws new` that stops part way
keeps its artifacts and its name reserved; use another name. Other
commands and workspace modes refuse
`cli/unsupported-on-macos` (exit 1) before it looks for a store, takes a lock
or reads a tree. Help is available for all commands. `ws list --stale` is a
usage error (exit 2). `checkpoint-recover --out` refuses there too (`recover/unsupported-on-macos`).

On Windows, `fs/link-unsupported` (exit 1) names a symbolic link, junction
or other reparse point encountered during capture or observation.
`save` skips links covered by `.ckptignore`. `diff`, `load`, `restore-files`
and `take` skip those that the checkpoint's own rules cover, and the last three
also those that today's `.ckptignore` names, unless the checkpoint holds files
there. See "Windows" in HAZARDS.md.

On Windows a bind link (Windows 11 24H2, made by an administrator with
`CreateBindLink`) shows another directory or file under a name in the tree;
it is not a reparse point. ckpt treats one as it treats a mount point
(HAZARDS W26):

- `save` names it in `files/mount-point-skipped` and reads nothing behind it,
  for a directory and for a single file alike.
- A restore (`load`, `restore-files`, `take`) that would write or delete
  there refuses `fs/mount-boundary` before changing anything.
- `gc` keeps a stale staging file in the store's `tmp/` that is one, and says
  so.
- A project or store directory that is itself a bind link is refused. A path
  that only passes through one above the directory is accepted, as a path
  through a junction is.
- `ws status` lists one under `mounts` and does not count its bytes.

Every entry ckpt opens is checked against its directory's own identity and
names (an 8.3 short name or another letter case is the same name), so a
volume that cannot list an entry's names or gives no file ids (FAT, exFAT,
some network shares), or one with 128-bit file ids (ReFS), refuses
`fs/mount-guard-unavailable`: ckpt supports NTFS on Windows.

`ws new` on Windows refuses `ws/new-parent-unsafe` when the parent folder's
owner is not you, the Administrators group, the system or TrustedInstaller,
or an access entry on the folder (including one that only new entries
inherit) lets anyone else delete or rename its entries, or change who may
(delete-subfolders-and-files, change permissions, take ownership or full
control). An access list ckpt cannot read refuses too. The message names who
and the `icacls` command that shows it. `Modify` given to Authenticated Users
or Users, the default on a secondary drive and in folders at the root of `C:`,
is accepted: the tree is built in a staging folder that is private from the
moment it is created (owned by you, with an access list that gives full
control to you and the system only and inherits nothing from the parent), so
no other account can rename or delete it while `ws new` writes it (HAZARDS
W28). The workspace's own folder is made with the same list and keeps it when
it is placed: on Windows a new workspace is yours and the system's only
(`icacls <workspace>` shows it), where on Linux it gets your usual
permissions.

`ws new` says so in its `access` line, and in `--json` as `access`: `private`, and
`grant`, the command below with `ACCOUNT` in it (only for a workspace that this
run made). To let another account or a service (a web server, a build agent) read
a workspace, add it to that list:

```
icacls '<workspace>' /grant '<account>:(OI)(CI)(RX)'
```

It reaches everything in the workspace, what is made later included, and
gives nobody else anything; `icacls '<workspace>' /remove:g '<account>'` takes it
back. `(M)` instead of `(RX)` also lets the account change, rename and delete
what is there. Do not use `icacls <workspace> /inheritance:e` for this: it adds
every entry of the parent folder, which on a secondary drive lets every
account that signs in to the machine change and delete the workspace's files
(what W28 is about).

`ws new` on Windows also needs its parent folder (or, for the default
`<project>.ws` folder it creates, that folder's parent) to be:

- on a local, fixed NTFS volume, not a network share, a removable disk, or a
  ReFS, FAT or exFAT volume (`ws/new-volume-unsupported`, which also covers a
  volume ckpt cannot read these facts from);
- not a case-sensitive folder (`fsutil file setCaseSensitiveInfo`): a folder
  made in one is case-sensitive too, and the workspace verbs assume NTFS's
  case-insensitive names (`ws/new-case-sensitive`);
- not inside a folder a cloud sync client keeps, such as OneDrive
  (`ws/new-cloud-sync`): the client would upload what the workspace writes,
  delete in the cloud what a later reclaim removes, and download what a rescue
  reads. ckpt asks the cloud files filter about the folder, compares it with
  the sync roots registered with Windows and the folders OneDrive records
  that it syncs (each account's folder and each SharePoint or Teams library,
  in the registry), and looks at the folder and every folder above it for a
  cloud file's reparse tag or attributes (offline, pinned, unpinned, recall on
  open or on data access). When the filter gives any answer other than "not
  a sync root" or "not on this volume", or the registry cannot be read, ckpt
  cannot tell and refuses (`ws/new-volume-unsupported`). A sync client that
  registers nowhere and marks nothing is not seen.

`save` and `diff` do not apply these rules: they read a OneDrive folder as
any other.

When ckpt deletes a workspace's files on Windows (`ws reclaim`,
and the cleanup of a failed `ws new`'s staging), it deletes read-only files and folders too, and refuses rather
than deletes:

- a file another program has open for writing, or mapped for writing
  (`ws/delete-failed`; nothing further is removed);
- a reparse point that is not a link: a cloud files placeholder, a
  compressed or deduplicated file, a socket (`fs/reparse-point-refused`);
- a case-sensitive folder (`fs/case-sensitive-directory`);
- a tree on a volume other than a local fixed NTFS one
  (`fs/unsupported-volume`), or inside a sync client's folder
  (`fs/cloud-sync-root`);
- on a volume or Windows that cannot delete with POSIX semantics
  (`fs/delete-semantics-unavailable`);
- a private staging folder whose owner or access list is not what ckpt gives
  one, because it was changed or an older ckpt made it
  (`fs/private-dir-changed`): nothing in it is removed, nor placed as a
  workspace. The message gives its full path; look at it, then remove it
  yourself. `ckpt ws new <name> --abandon` frees the workspace's name and leaves
  the folder as it is.

Under an ignored folder, names a checkpoint path cannot hold (`CON`,
`trail.`) are deleted by the name Windows lists.

`ckpt ws reclaim <workspace>` on Windows does what it does on Linux, and:

- **A tree in use is refused** (`ws/in-use`, exit 1), with each program named
  by file name, process id and what it has in the tree. A terminal or an
  editor opened in the folder counts, and so does `ckpt` itself when it is run
  from inside the workspace. The dry run finds what would stop the delete: a
  folder in use, a running program, a loaded DLL, a file open for writing.
  `--yes` finds the rest, because Windows does not rename a folder while
  anything in it is open: it tries for two seconds, then names the programs,
  with the tree in its place. With `--json`, `details.holders` (in a plan,
  `blockers[].holders`) lists `pid`, `command`, `mine`, `how` (`directory`,
  `file` or `stream`), `path` and `entries`.
- **What cannot be found out refuses as that** (`ws/cannot-tell`, exit 3),
  with the entries that gave no answer: `unanswered` beside `holders`.
- **The whole tree is looked at first**, ignored folders included, so every
  refusal in the list above comes from the plan, with the tree whole. A
  junction or symbolic link under an ignored folder is removed as a link; what
  it leads to is not touched.
- **Named data streams are not saved.** The plan says how many files and
  folders carry one, and which first (`named_streams` in `--json`; the
  `Zone.Identifier` mark of a download is not counted), before `--yes` deletes
  them. Streams that were added after the plan refuse (`ws/streams-changed`,
  exit 1), so that none is deleted that you were not told of. While nothing
  has been deleted the tree is moved back, and any change counts. Once the
  delete has begun (a run that was stopped and is run again) the tree stays in
  the trash, where the message says it is, and only a stream that the plan did
  not name refuses; above 1,000 streams ckpt cannot tell which those are, and
  refuses once. Copy what you need, then run the same command again: it goes on
  with the streams as it has just listed them. Changed content of a stream that
  was named is not noticed. The result says how many files and folders with
  streams were deleted, by all runs together (`named_streams_deleted`); after a
  run that was killed this is the least it can be
  (`named_streams_deleted_at_least` is `true`, and the text says "at least").
- **`.ckpt-trash` is yours and the system's only.** One that is there already
  with another owner or access list is refused (`fs/private-dir-changed`) and
  left alone: look at it, then rename or remove it.
- **The way back** is `ckpt ws restore` ([below](#ws-restore-on-windows)), or the
  files alone with `ckpt restore-files <head> --root=<empty dir>
  --accept-different-root`. Both are printed with the store filled in.
- A program that begins to run or load a file of the tree after the last look
  can stop the delete part way (`ws/delete-failed`, with the programs in
  `details.holders`). The rescue is complete by then; close the program and run
  the same command again.
- A step that takes more than two seconds is named on stderr (not with
  `--json`).

On Windows a program can ask to be told before its file is opened or deleted,
and the command then waits until it lets go. One that does so within 40 seconds
is not noticed. After that the command refuses instead of waiting for ever:
`fs/held-open` with `details.why` `no-answer` and `details.waited_ms`, or the
verb's own refusal. Waits that run out take at most 120 seconds of one command
together, however many files it meets (160 when it works on several at once),
and 10 more to put back what had been moved or to finish a replacement.
After that it refuses such a file at once. On a network share the server
decides, and takes about 35 seconds for each file.

The commands that ckpt prints on Windows are for PowerShell, with paths in
single quotes (an apostrophe is doubled: `'C:\Users\O''Brien\x'`). **Never
paste them into `cmd.exe`.** It ignores single quotes: in a path with an `&`,
what follows the `&` runs as a command of its own, and `%NAME%` is replaced.

### `ws adopt` and `ws save` on Windows

`ckpt ws adopt <path>` makes a folder that ckpt did not make a workspace, and a
reclaim may delete that folder later. So on Windows it looks at the place and at
every entry first, and refuses what a reclaim must not touch or could not
remove. A refusal leaves the folder as it was and registers nothing.

| Code | What is refused |
|---|---|
| `ws/adopt-project-root`, `ws/adopt-project-folder` | the project itself, and a folder of it without a `.git` (or `.jj`, `.sl`) of its own |
| `ws/adopt-submodule` | a folder that Git calls a submodule of a working tree above it. A clone or a worktree that only lies in one, in an ignored folder say, is adopted |
| `ws/inside-store`, `ws/store-inside-tree` | a folder in the store; one that holds the store or the project |
| `ws/adopt-home`, `ws/adopt-drive-root` | your home folder or a folder that holds it; the root of a volume: a drive, or a folder that a volume is mounted in |
| `ws/adopt-system-folder` | the Windows folder, both Program Files, `ProgramData` and the public profile, anything in them or that holds them, and the folder of all users' profiles |
| `ws/adopt-link` | a junction or symbolic link named as the folder. The message has the command for the folder itself |
| `ws/adopt-ckpt-folder` | a folder in `.ckpt-trash` or a staging folder of ckpt |
| `ws/contains-workspace`, `ws/inside-workspace` | a folder that holds another workspace (of any store) or a store, at any depth; one inside a workspace |
| `ws/other-store` | a workspace of another store. The message says how to take it over when that store is gone |
| `ws/marker-of-another` | (every system) a folder registered as one workspace that carries the marker of another one of this store, whose tree was moved or copied there. The message has the way out for either case |
| `ws/marker-locked` | a marker that is read-only (the message has the `attrib` command) or that another program has open |
| `ws/busy` | the folder was moved or replaced, or another store adopted it, while the command ran. No folder becomes the workspace of two stores |
| `ws/adopt-foreign-owner` | any entry that another account owns. The message names the first few, and the `takeown` command |
| `ws/adopt-parent-unsafe` | a parent folder that others can rename entries in, by the rule of `ws/new-parent-unsafe` above |
| `ws/adopt-volume-unsupported`, `ws/adopt-case-sensitive`, `ws/adopt-cloud-sync` | the places that `ws new` refuses, for the folder and for its parent |
| `ws/path-invalid` | a path that only the `\\?\` form can write |
| `fs/mount-boundary` | a bind link at the folder, below it, or on the way to it |
| `fs/reparse-point-refused`, `fs/case-sensitive-directory` and the other codes of a delete above | entries that a reclaim would stop at, ignored folders included: cloud placeholders, unknown reparse points, case-sensitive folders |
| `ws/quarantined`, `ws/stale-held`, `ws/reclaiming`, `ws/creating` | the tree of a workspace that another command has in hand, wherever it was moved |
| `ws/cannot-tell` (exit 3) | an entry that cannot be read, or a question that got no answer. Also the marker of another store that cannot be looked at now (see "A copied or moved project"). Also a workspace record that cannot be read, which may be of this folder, and a store outside its project that nothing was saved to yet, which does not say where the project is: save the project first |

Links below the top do not refuse: a reclaim removes a link, not what it leads
to. Nor do named data streams. No checkpoint holds them, so `ws adopt` says how
many files and folders have them (`named_streams` in `--json`, with the first few
in `sample`); `ws reclaim <workspace>` counts them again in its plan, and a stale
reclaim leaves such a workspace alone.

The access lists of the folder are not changed. A folder that `ws new` makes is
yours and the system's only; an adopted one keeps what it has, which on a second
drive often lets every account that signs in change the files in it. Then `ws
adopt` says so in one line, with the accounts and the `icacls` command that shows
the list. In `--json` that is `changeable_by`: `accounts`, empty when nobody else
may, and `command`.

One folder is one workspace, however its path is written: in other letter case,
with `/`, by an 8.3 name, with `\\?\` in front, through a `subst` drive or a
junction further up. The record has the folder's own path. When a folder above it
was moved and a junction left in its place, `ws adopt` of either path follows the
workspace to its new path.

The marker goes in under a temporary name and takes its place in one step. It
replaces only what ckpt read there. A marker that is a link or a folder is
refused, and so is a read-only one. The line in Git's `info/exclude` is added at
the end of that file, in one write and under the file's lock. An exclude file that
is a link, is reached through one (a `.git` that is a junction, or a `.git` file
whose path has one in it), has a second hard link, or is held by another program
is left alone, and a note says that Git will show the marker. If
the record cannot be written, the marker is taken out again; if that fails as
well, the message says so, and the next `ws adopt` replaces it.

Adopting writes down how far the volume's change journal is, as `ws new` does, so a
stale reclaim can tell later that nothing changed since. On Linux the marker's own
write does not count as activity; on Windows it does, so an adopted workspace is
never idle sooner than `--idle` after it was adopted.

`ckpt ws save <workspace>` does on Windows what it does on Linux, with the limits
of `ckpt save` there: a junction or symbolic link that is not ignored refuses
(`fs/link-unsupported`), a bind link is left out and reported
(`files/mount-point-skipped`), and a file that another program has open without
sharing its reads refuses, with nothing saved. Named data streams are not saved,
and `ws save` does not say so; `ws adopt` of the same path does. `ckpt save` of a
workspace's folder, or of a folder in it, refuses `save/workspace-tree` by every
way to write the path, and prints the `ckpt ws save` command to run.

### What a stopped `ws new` keeps (Linux and Windows)

`--continue` finishes a `ws new` that stopped, `--abandon` lets go of it. Neither
takes what it finds for its own by its name or place.

- **Work that somebody put in the hidden folder is kept.** Before the tree is placed,
  ckpt compares the folder a run builds in (`.ckpt-wsnew-...`) with the commit. A
  file is ckpt's when it has the commit's bytes. While the checkout was under way,
  or after a restart of the machine, it is also ckpt's when it has them up to where
  the kill or the power loss cut it short, and is still of the same kind: neither
  makes a program of a file, or a file of a link. All else is somebody's: another
  file (ignored ones too), another content, anything in the folder of a submodule,
  an empty folder, a link that Git does not write there, (on Windows) a named
  stream, a file beside the tree.
  When the tree has to be built again, `--continue` refuses
  `ws/new-staging-changed` and names it, and `--abandon` leaves the folder whole
  and says where it is. When the tree was whole already, `--continue` goes on: what
  was changed in it is in the workspace as it was put there, what was put beside it
  stays in that folder, and a note names both. When the files cannot be compared
  (Git fails or takes too long, a file that is cut short has a line end in its name
  or a blank before it, or a file is over 256 MiB, in the folder or as Git's
  filters write it), `--continue` refuses
  `ws/new-git-unanswered`, and `--abandon` leaves the folder whole.
- **What is in the place of the folder, or of the private registration, is not
  followed or removed** when it is a link or a file (`ws/new-staging-changed`).
  A folder that others can use by then is left whole: on Linux one that they can
  write in, or that lets them into a tree that they can write in
  (`fs/private-dir-changed`), on Windows one whose owner or access list is
  not what ckpt gave it.
- **The project may have moved.** When the repository is not where the run began
  in it, is gone, or is another project's (the project was copied, or the record
  is from another system), `--continue` refuses `ws/new-resume-changed`.
  `--abandon` lets go of a moved project's run where it is now. Of a copied one it
  drops only the copy's record and the copy's registration: the first project's
  run stays as it is, and can go on there. The record names the store that began
  the run, because a copy of a project whose repository is not in it (a linked
  worktree, a Git directory elsewhere, a folder of a larger repository) has the
  same repository; a run that an older ckpt began has no such name, and is judged
  by its repository alone. Where that store cannot be looked at, the run is not
  taken for this project's. When Git itself refuses the repository (its settings
  are broken, or another account owns it), the run is still this project's:
  `--continue` waits until Git answers, and `--abandon` ends the run.
- **What cannot be read is no answer.** `--continue` refuses: `ws/cannot-tell`
  (exit 3) for the target, when a program holds the marker of the tree there, say,
  and `ws/new-staging-changed` for the run's own folders. `--abandon` ends the run
  all the same. It leaves what it cannot read as it is and names it. Only when the
  repository's `worktrees` folder cannot be listed, or ckpt's lock there cannot be
  removed, does it stop too: no lock outlives the record that names it.
- **Git settings that changed meanwhile** are not asked again for a tree that was
  whole already: its files have the line ends and filters that were set when the
  run wrote them, and a `config.worktree` made since is not in its registration.
  `--abandon` and a new `ws new` use the settings of now.
- **A run goes on as it began.** `--continue --sync` of a run that began without
  `--sync` refuses `ws/new-sync-not-begun`.

### `ws new --continue`, `--abandon` and `--sync` on Windows

They do what [they do on Linux](#a-new-workspace-ws-new), and keep [what they
keep there](#what-a-stopped-ws-new-keeps-linux-and-windows), with these differences.
Every refusal of a run that is not finished ends with the commands that end it,
for PowerShell and with the store filled in.

- **The place is asked again**, when the run goes on, before Git hears of it and
  right before the tree is renamed into it: `ws/new-parent-moved` when the folder
  above the target is not the one it was, or a link is on the way to it, and the
  refusals of a plain `ws new` when others may now change it or it is in a synced
  folder. The default `<project>.ws` folder is made again when it is gone; one
  given with `--path` is yours (`ws/new-no-parent`).
- **`--abandon` keeps the branch that the run made**, as on Linux. It names the
  branch, and the command that removes it: `git branch -d`, which Git refuses when
  the branch has commits that are nowhere else. When a worktree has it checked out
  there is no command. A later `ws new` of that name refuses
  `ws/new-branch-exists`, and says how to work on the branch or remove it.
- **A revision that moved meanwhile** is told: the workspace is made at the commit
  the run planned.
- **`--sync`** flushes, one by one, every file and folder of the tree, the private
  registration, the branch with its log, the registration, the record, and each
  folder that leads to one of them, and says `synced` only when Windows flushed
  each. There is no flush of a whole volume without an administrator. It refuses:
  - `ws/new-sync-unavailable`, before anything is written, when a folder that gets
    an entry cannot be flushed. Windows flushes a folder only for an account that
    may add files to it;
  - `ws/new-not-durable`, before the tree is placed, when a file or folder of it
    was not flushed. A symbolic link in the tree is one: Windows cannot be asked
    whether a link is on the disk;
  - `ws/new-placed-not-durable`, when the tree is in its place and something that
    leads to it was not flushed. The workspace stays `creating`, and `--continue`
    asks again. When only the last of it, the record that says `ready` or the
    removal of ckpt's lock, was not flushed, the workspace is ready and the
    message says so.

  Without `--sync`, a folder that Windows did not flush
  after the tree was placed is named in a note.
- **Who may use the workspace is read, not assumed.** When its access list was
  changed while the run was stopped, the `access` line says so, and `--json` has
  `access.private: false`.

### `ws new --recycle` on Windows

`ckpt ws new <name> --recycle` and `--recycle-from` do on Windows what [they do on
Linux](#recycling-a-released-workspace-ws-new---recycle), `--continue` and `--abandon`
of a stopped one included, with these differences.

- **When it pays off.** When the build output costs much to make again and the new
  commit changes little of it: many dependencies, few changed files. Every file that
  stays is read to prove that it is saved, and `.ckptignore`d output is looked
  through, so a recycle costs more as the tree grows, by about 0.08 ms for each
  carried entry. When most of the project must be built again anyway, a fresh
  workspace is about as fast. A plain `ws new` weighs that with Windows' own
  numbers ([when ckpt chooses](#when-ckpt-chooses-the-route)): a `target/` of
  several hundred thousand entries is passed over unless `ckpt.buildSeconds`
  says builds take longer than its switch (some 40 s at 500,000 entries). `--recycle` recycles whenever it can.
- **Which programs keep it away.** Anything that has a file or folder of the tree open
  in any way, works in it (a terminal, an editor), watches it, runs from it, has
  loaded a DLL of it or has a file mapped for writing: `--recycle` makes a fresh
  workspace and says why, `--recycle-from` refuses (`ws/recycle-in-use`, with the
  program). That takes milliseconds, and not the long look of `ws reclaim --stale`; it
  is asked in the plan, again right before the first change, and when a stopped
  recycle goes on. A program that keeps the answer waiting is "cannot tell"
  (`ws/cannot-tell`). Not noticed are programs that can only read: one that has a file
  mapped for reading and no handle on it, and one that opened a file by a hard link
  that is outside the tree. Nothing of them can be lost, and they do not see the new
  files (HAZARDS W58). A virus scanner that looks at a file for a moment is waited
  for, two seconds at most; this was not measured with Microsoft Defender scanning the
  folder.
- **Line endings decide whether a commit can be recycled into.** A recycle writes the
  files as the commit has them. Git for Windows comes with `core.autocrlf=true`, and
  writes CRLF for every path whose attributes leave its line endings undecided (no
  attribute, `text`, `text=auto`): then the checkout is Git's to write, and a fresh
  workspace is made (`ws/recycle-git-path` with `--recycle-from`). To recycle, pin
  every path in `.gitattributes` (`* text=auto eol=lf`, with `binary` or `-text` where
  wanted): then `core.autocrlf=true` converts nothing, as Git judges it, and the
  commit is recycled into. Without such attributes, set `core.autocrlf` to `false` or
  `input` in the repository, with `core.eol=lf` or `eol=lf` where `text` rules apply.
  The last value of a setting counts, as for Git. A commit with a symbolic link anywhere (a `CLAUDE.md` that leads to
  `AGENTS.md`, say) is always Git's, so it is never recycled into.
- **What is placed is newer than all the build output that was carried**, so that
  Cargo, MSBuild and others build it, also after a build that somebody ran while the
  recycle was stopped. Output that says it was written more than two
  seconds in the future is refused (`ws/recycle-future-times`): no time could be both
  newer and true.
- **What Windows keeps and no checkpoint holds is refused**: a named stream on
  anything that is not build output (`ws/recycle-streams`; the mark of a download,
  `Zone.Identifier`, is not counted), and a file or folder there that another account
  owns (`ws/recycle-foreign-owner`), an empty folder too. Both are asked again before
  the first file is removed. Build output stays as it is, so it is not asked.
  Case-sensitive folders, placeholders of cloud files and junctions among the files
  are refused as by `ws reclaim`; junctions in the build output (pnpm) are carried and
  never entered.
- **Names.** A commit with two names that are one on Windows, or one that spells a
  folder which holds build output in another way, is refused
  (`ws/recycle-path-conflict`). One with a name that Windows cannot have is not
  recycled into either (`ws/recycle-git-path`). A path of more than 259 characters is
  written, but Git reads it only with `core.longpaths=true`: without that, `git status`
  in the workspace fails (as in one that `ws new` made; HAZARDS W25).
- **Files with another name outside the tree** (hard links) are never written in, and
  keep their times, attributes and access list there. One that the new commit keeps is
  written as a file of its own.
- **Who may use the tree is left as it is.** A workspace that `ws new` made is private
  to you. When somebody changed that, the recycle says so in a note.

### `ws restore` on Windows

`ckpt ws restore <workspace>` does on Windows what [it does on
Linux](#bringing-a-workspace-back-ws-restore), with these differences.

- **Nothing at the target is replaced, not even an empty folder**
  (`ws/restore-target-exists`). Linux replaces an empty one. An empty folder on
  Windows can have an access list, named streams or a program that watches it, and
  Windows cannot exchange it for the tree in one step. The refusal has the command
  that removes it, which does nothing to a folder that is not empty by then. What
  appears at the target while the restore runs stays too:
  the restore then ends, takes its own work away and keeps the rescue
  (`ws/restore-target-appeared`).
- **Where a tree may go** is what `ws new` and `ws adopt` ask: a local NTFS volume
  (`ws/restore-volume-unsupported`), not a case-sensitive folder
  (`ws/restore-case-sensitive`), not one that a sync client keeps
  (`ws/restore-cloud-sync`), a parent that nobody else may change
  (`ws/restore-parent-unsafe`), no bind link on the way, and not the project, a
  folder of it, a home, one of Windows's or ckpt's own folders. It is asked in the
  plan, again before anything is written, and again before the tree is placed.
- **The tree comes back private**: it is yours and the system's only, as `ws new`
  makes one, whatever the folder was before. The report has the `icacls` command
  that lets another account read it.
- **A rescue that Windows cannot hold as it was saved is refused whole**, before
  anything is written: it holds symbolic links (`ws/restore-links`), a name Windows
  cannot have (`files/names-unwritable-on-windows`), names that differ only in case
  (`files/case-collision`), or a name that Git or ckpt keeps, ckpt's own marker at
  any depth among them (`ws/restore-names-protected`). Most such rescues were saved
  on Linux or macOS, and come back there. One that was saved on Windows itself can
  be refused too: a file that is really called `PROGRA~1` is saved, but is not
  written, since the name may stand for another one. The refusal prints the `ckpt
  take` that gets the other files out; the refused ones come back with ckpt on
  Linux, from a copy of the store. File modes are not kept, and paths of more than
  259 characters are restored; the report says both.
- **A program that has a file of the new tree open** (a virus scanner, an indexer)
  can keep it from being placed: `ws/restore-place-failed`. Run the command again.
- **Something that appears at the target of a linked worktree** after its
  registration was published stays, and the restore stays unfinished, with the tree
  in its container (`ws/restore-placing-blocked`). Move what is there away and run
  the command again, or let go of the restore.
- **An error before anything is public is undone at once**: the registration that
  was being built and the container go, and the workspace is `reclaimed` again.
- **A container that somebody opened to others is not used**
  (`fs/private-dir-changed`), and neither is one whose folder `tree` was opened, or
  that a link or a file took the place of: nothing in it is placed or removed, and
  no command is printed that removes it. `--abandon` lets go of the restore, leaves
  the folder for you and lists it under `kept`.
- **One of the registry's records that cannot be read** stops every restore
  (`ws/cannot-tell`), since it may be of the same folder.
- **A workspace whose name has a `"`**, which Windows PowerShell 5.1 does not pass
  on as it is written, is named by its id in the commands that are printed. `ws
  new`, `ws adopt` and `--name` refuse such a name on Windows.

Write a path with a space in it without a `\` at its end. Windows PowerShell 5.1
passes `--root='C:\a b\'` to a program with the closing quote inside the path and
the rest of the line behind it. ckpt refuses such a path (`cli/usage`, exit 2)
and does nothing.

Every verb that takes the store lock waits for it: it retries with exponential
backoff (10 ms doubling to 500 ms, jittered) until the timeout, then refuses
`lock/timeout`. The message is one sentence naming the holder (pid and host);
`--json` adds `details.owner`, `reason`, `waited_ms`, `timeout_ms` and
`retryable: true`. A holder that died on this host is taken over at once, with
no wait; a holder on another host is never judged dead and is waited out.

## Where the store may live

On a local filesystem. The store lock is an OS lock (`flock` on Unix,
`LockFileEx` on Windows) on `<store>/lock.guard`, and those are unreliable on
network filesystems (NFS, SMB, some FUSE mounts): they may silently fail to
exclude another writer. Keep a store on a local disk; to work on one tree from
several machines, give each machine its own store.

On macOS, store writes require an APFS volume. `init`, `save`, the history
commands and other store writers refuse with
`store/unsupported-filesystem` (exit 1) before changing anything if the held
directory reports another filesystem or its type cannot be read. With
`--json`, `details.filesystem` contains the reported type or `null` when
unknown. Restore and GC previews and commands such as `heads`, `log`,
`show` and `verify` can still use existing stores on other volumes. A project
on exFAT can be saved into an APFS store. Support for stores on external exFAT drives is
planned in [#53](https://github.com/JimmyMederos/checkpoints/issues/53).

## The store and Git

In a Git repository the store is a directory that Git does not know.
`ckpt init` adds its path to the repository's local `info/exclude` (the common one, for a
linked worktree), so `git clean -fd` leaves it and `git add -A` does not stage it.
Nothing is added when some ignore rule covers the store already, and no
tracked file is changed. `ckpt save` and `ckpt ws new` add the line for a store that an
older version made, and say so in the run that does.

- **`git clean -fdx` deletes the store**, with every checkpoint in it. `-x` means
  ignored files too, and ckpt cannot prevent it. Use `git clean -fdx -e .checkpoints`, or
  keep the store outside the repository (`--store`).
- **A store that Git tracks** stays in every commit, whatever is ignored. `init`, `save`
  and `ws new` warn and name the `git rm --cached` command that takes it out of
  the index and leaves it on disk. They do not change the index. Commits made
  before still hold what was saved.
- When a later `!` line of `info/exclude` takes the store back, the line is added
  again below it. When the line cannot be written, or a `.gitignore` takes it back,
  the command warns, naming the rule, and still does its own work.

`--json` says it in `store_exclude`, present only when there is something to say:
`added` (the line, or `null`), `tracked`, `untrack_command` and `error`.

## Which store, and which directory

Like git finds `.git`, a command that is not given `--store` walks up from the
working directory to the nearest directory that holds a `.checkpoints`.

- **The nearest wins, even when unusable.** A project nested inside another
  uses its own store. If the nearest `.checkpoints` is not a usable store the
  search ends there with a refusal (`store/config-unreadable`, below); it is
  never skipped in favour of an outer one.
- **The walk follows the real path** of the working directory (a symlinked
  working directory finds the store of the directory it really is).
- **It stops at the top of a filesystem.** A directory that is a mount point
  (Linux: the mount table, which also catches a same-device bind mount), or sits
  on a different device or Windows volume than its parent, is the top: the walk
  does not cross into another filesystem. An unreadable mount table stops it too.
  Off Linux only the device or volume check applies.
- **It never looks above home.** The parent of a home directory is not searched,
  so a stray `/home/.checkpoints` cannot capture every user's work. Home is
  `$HOME`, `%USERPROFILE%` (and `%HOMEDRIVE%%HOMEPATH%`), and the account
  database's entry for the effective user (a plain read of `/etc/passwd`; names
  served by NSS, such as LDAP, are not found and read as "home not known"), each resolved to a real directory, so
  a missing or wrong `$HOME` (cron, systemd, `sudo`) does not turn the real home
  into an ordinary project. Homes are compared by directory identity, not by
  path: a bind mount of home somewhere else is home too.
- **A store in home is not adopted from below.** If the store found is in a home
  directory (including a bind of it) or at the root `/` of the filesystem, and the
  working directory is not that directory, the command refuses
  `cli/discovered-home` and does nothing. The same refusal applies when no home
  directory can be resolved at all, since nothing then says the store is not
  home's. Use the store from its own directory, run `ckpt init` here, or pass
  `--store` (and `--root` for `save`). A store at the root of another volume (a
  project on its own disk, a Docker bind of the working directory) is ordinary
  and is used from below.
- **A mutating verb says which store it changed** when it was found above the
  working directory: text output ends with `store: <path>` and `--json` documents
  carry `store`. The mutating verbs are `save`, `fork`, `delete`, `overwrite`,
  `undo`, `redo`, `load`, `take`, `restore-files`, `gc`, `upgrade`, and
  `ws adopt`, `ws save`, `ws release`, `ws forget`, `ws verify` and `ws reclaim`.
- **Inside a workspace tree, `ckpt ws ...` uses the store its marker names.**
  When the walk passes a `.checkpoint-workspace` marker before it reaches a
  store (a sibling git worktree has no `.checkpoints` above it at all), the
  `ws` commands use the store that marker names, as `ws status` always has.
  `ws status` without a path is of that workspace also in a folder of it. A
  worktree that `ckpt protect` registered has no marker, and the id in Git's
  folder of it (`ckpt-id`) is one, for every rule here. It names no store: that is
  the `.checkpoints` in the folder of the repository's main worktree, whatever store
  lies in the worktree or on the way. The id counts only where that store has the
  workspace with this very folder of Git's; else it is as if there were none. In a
  worktree that is not registered itself, inside a workspace or below the project's
  own folder, `ws status` is of that worktree, and says so.
- **A workspace argument that is `.` or `..`, or has a separator in it, is a path,**
  never a name. A record whose name reads as one is damaged.
  A marker that cannot be parsed is refused (`ws/status-identity`), not
  skipped. Other commands are not redirected. Where they find no store above the
  tree they are refused `cli/workspace-tree` (`save`: `save/workspace-tree`),
  which names the workspace and the command to use: `ckpt ws save <name>` for
  `save`, and for `log`, `show`, `diff`, `take`, `load` and `restore-files` one
  that names the project's store and the workspace's own head. A marker
  whose store does not list the tree (a copy of a workspace) names nothing.
- **`init` never discovers.** It creates a store where it stands, or where
  `--store` says, and never adopts one further up. In a registered workspace, or
  in a folder of one, it refuses `cli/workspace-tree`: the workspace has its
  project's store. For a separate project there, state the store with `--store`.
- **Restore verbs do not follow the store's directory.** `load`, `take` and
  `restore-files` act on `--root` or the working directory only. Run from a
  subdirectory of a project, they are refused `files/root-mismatch` by the root
  identity guard before anything is deleted.
- With no store found, the refusal is `cli/no-project`, naming where the search
  started and why it stopped.

Two test hooks, `CHECKPOINT_ALLOW_TEST_HOOKS=1` and `CHECKPOINT_RS_PASSWD_FILE`
(a file read in place of `/etc/passwd`), exist only in builds compiled with the
off-by-default `test-seams` Cargo feature (used by the test suite). Default
builds, `--release` and `--profile dist` included, do not compile them in;
building with `--features test-seams` or `--all-features` does. They are not an
operator interface.

## `ckpt save`

```
ckpt save [-m <message>] [--allow-unchanged] [--root <dir>] [--store <dir>]
```

`save` needs no flags: it saves the project directory (the one holding the
store) as a new checkpoint on the current head. `--files` is still accepted and
does nothing. Its first line is `saved <id> onto head <head> (root <dir>)`, and
`--json` carries the same directory as `root`. A tree identical to the head's tip
writes nothing (`nothing changed since <id> ...`) unless `--allow-unchanged`, and
a message given then is not recorded.

**It checks that it is saving the right directory.** Saving the wrong one would
make the next `load` delete what is not in it.

- When the pairing is inferred (the store was found by walking up, or `--root` or
  `--store` alone was given), the directory must match the root identity the
  store's current head was captured from, or nothing is saved:
  `save/root-mismatch` (a moved or copied project), or `save/root-unconfirmed`
  when the recorded identity is from an older version and cannot confirm it.
- The check applies to the first save too. A store with no head yet confirms only
  its own directory: any other directory is `save/root-unconfirmed`.
- Giving both `--root` and `--store` states the pairing, and it is taken as
  stated.
- A store not named `.checkpoints`, with no `--root`, has no directory to infer:
  `save/no-root`.
- A workspace tree (one carrying the `.checkpoint-workspace` marker, or
  registered by path) is never saved onto the project's head:
  `save/workspace-tree`, which names `ckpt ws save <name>`. Nor is a folder
  inside a workspace of this store, also when `--root` and `--store` are both
  given. The project directory itself may carry the marker and still saves; so do
  a project that has its own store inside a workspace, and a folder of another
  store's workspace when `--root` and `--store` state the pairing.

**It saves the whole tree or nothing.** What [`.ckptignore`](#ckptignore-what-a-save-leaves-out)
leaves out is skipped, and without that file the [build output](#detected-build-output) that
is detected, which the output names (`policy` in `--json`); anything else it cannot record
refuses the save, naming
the path, rather than writing a checkpoint that is silently short:

- a file over **256 MiB**: `files/file-too-large` (`details.size`,
  `details.limit`). The limit is per file and fixed; leave the file out with
  `.ckptignore`.
- a file or directory it cannot read: `files/unreadable-file`,
  `files/unreadable-directory`.
- a name it cannot record portably (a colon, as in an ISO timestamp, a trailing
  dot or space, a reserved device name such as `con`, a backslash, or a name
  that is not UTF-8): `files/unreadable-directory` with `details.code`
  `invalid-name`. `details.pattern` is the `.ckptignore` line that leaves exactly
  that path out (for example `/logs/run-2026-11-02T10:00.log`). A name that is
  not UTF-8 is shown, and matched by `.ckptignore`, with each invalid byte
  written `\xNN`: `caf\xe9.txt`.
- a file that keeps changing while it is read: `files/changed-during-capture`
  after three attempts. Stop the writer, or leave the file out.

**Git worktrees inside the project are left out.** A directory below the root
whose `.git` is a file that names `<repository>/worktrees/<id>` (what
`git worktree add .claude/worktrees/x` makes) is another checkout with work of its
own. `save` says how many it left out, in one line and as the notice
`files/nested-worktree-skipped` (`total_skipped`, and `rows` with each). Each
is saved on its own: by [`ckpt protect`](#every-worktree-of-a-project-ckpt-protect), or
with `ckpt ws adopt <path>` once, then `ckpt ws save <path>`. `ws status` of a
tree with one in it says "cannot tell" (exit 3) where it would say "saved". Nested clones
and submodules are saved as before, without their `.git`. The directory being saved
may itself be a worktree.

**`-m` / `--message <text>`** stores a note on the checkpoint, shown by `ckpt log`
and `ckpt show`.

- Leading and trailing whitespace is trimmed; a message that is blank after
  trimming is `cli/usage`.
- At most 1000 characters (`save/message-too-long`).
- A newline is allowed. Other control characters (Cc) and the invisible or
  direction-changing format and separator characters (Cf, Zl, Zp) are refused,
  `save/message-control-characters`, except the zero-width joiner and non-joiner
  (U+200D, U+200C), the direction marks LRM, RLM and ALM (U+200E, U+200F,
  U+061C) and the soft hyphen (U+00AD), which real text needs.
- The message is part of the record, and so of the record's id (see
  [`STORE-FORMAT.md`](STORE-FORMAT.md) §3.1). The same tree saved with a different
  message is a different checkpoint.

**When the history is damaged**, the files of today can still be saved:

- A damaged checkpoint older than the current one stops no save. `verify` names it,
  `log` ends at it (`DAMAGED`, `stop_reason: "damaged"` in `--json`), and `heads` says
  `size unknown` for every head whose history has it.
- If the current checkpoint itself is damaged or missing, a save has no parent to
  name and refuses. The message has the commands that save the files and keep the
  older history: for the current head, `ckpt fork <the one before> --yes --load`, then
  `ckpt save`.
- A damaged line in `journal.jsonl` stops no command that adds to the journal. The
  line is left as it is and a notice says so (`journal/damaged-line`). `undo` and `redo`
  do not go back past it (`journal/torn-interior`), `journal` says which line is missing
  from its list (`damaged_lines` in `--json`), and `gc` refuses, before it closes or
  deletes anything, until the file is put back from a copy, or the line is deleted from
  it by hand. If a crash also left the last line unfinished, the next command ends it
  and the notice names it as damaged too; `undo` and `redo` refuse until then.

## Other commands

- **`diff`** reports changed paths and limits line hunks to text files whose
  sides each fit within 8 MiB. Larger files still appear in the path list with
  `hunks_state: "too-large"` in JSON. Live file hashes can be computed by
  streaming under the usual FILES read limit.
- **`log`** prints one line per checkpoint: short id, age, files changed against
  its parent, the heads naming it, and the first line of the message
  (`3fa9c1d2  3h ago    1 file changed        (main)  before the refactor`). It
  shows the newest 20 entries within a 30-day window; `--all` lifts the window,
  `--limit` shortens the list and says so. In `--json` an entry has a `message` key
  if it was saved with one. A damaged checkpoint is the last entry, with
  `state: "damaged"`, the `code` of what is wrong, and `null` for `short_serial`, `ts`,
  `lanes` and `parents`; `stop_reason` is then `"damaged"` and `complete` is `false`.
- **`heads`** leaves out safety heads: the ones ckpt makes before it overwrites
  something (`pre-load-*`, `pre-take-*`, `pre-restore-*`, `pre-abort-*`, a reclaimed workspace's
  rescue). A head counts as one only by the `rescue` stamp ckpt wrote, never by
  its name, and only while nothing has been saved onto it since; a line says how
  many are hidden and `--all` lists them. The `--json` document and `gc`'s
  retention are unaffected. If `current-head.json` is malformed JSON, `heads`
  and `save` refuse `json/malformed` naming `current-head.json`.
  If any head's reachable set is incomplete, `exclusive_bytes` is `null`
  (`unknown only here`) for every head. A head whose own checkpoint is damaged is
  listed with `tip_state: "damaged"`, and `short_serial` and `ts` are `null`. `divergence`
  is `null` for the head that the others are compared with, and for every head where
  damage keeps the two histories from being compared. A head with a complete reachable set still reports its own
  retained bytes and count.
- **`undo` and `redo` move heads and change no files**, and say so (`files_changed`
  is always `false` in `--json`). After the undo of a `load` the directory still holds
  what the load wrote. `undo` then prints the `ckpt restore-files` command for the
  copy that this load made of the files before it began (for one finished with
  `--continue`, the first copy). As printed it shows the plan; with `--yes` added it
  acts. It does not move the current head, so the next save goes where it went before
  the load. `--json` has it in `before_load`: `checkpoint`, `command` and `reason`,
  which says why there is no command: the directory held no files, the load changed
  none, the copy is no longer in the store, or an older ckpt made the load and did
  not record its copy.
- **`delete`** reports the bytes that may become collectible after retention
  in `freed_bytes_after_retention`. When a head's reachable set is incomplete,
  the estimate is `null` in JSON and `unknown` in text; the delete itself still
  goes ahead if the head passes the usual guards.
- **`verify`** checks records, heads, `current-head.json`, the journal, every
  referenced object, and pack files, answering INTACT (exit 0), DAMAGED (exit 1),
  CANNOT TELL (exit 3), or UNKNOWN SCHEMA (exit 3) without modifying the store.
  An unsupported head or record schema, or a file list that a newer ckpt wrote, is
  listed as `unknown-schema`. A damaged or missing part of a file list is one finding
  however many checkpoints use it; `covers` says which files it lists ("the files from
  `a` up to, not including, `b`"), and the next `save` of a directory that still has
  those files, as they were, writes the part anew. Confirmed
  damage still sets the overall verdict to DAMAGED. For `current-head.json`,
  absence is fine; invalid UTF-8, malformed JSON, or a non-object / missing string
  `name` reports DAMAGED (`current-head-readable`, naming `current-head.json`);
  an I/O or read-budget error reports CANNOT TELL. For packs under `objects/pack/`,
  I/O errors and newer pack format versions report CANNOT TELL (`pack-readable`),
  while truncated, corrupt, or non-regular entries report DAMAGED. Objects
  retired by GC — including packed objects dropped before an interrupted run
  wrote its `swept.jsonl` rows, once recovery finishes — read as `retired`, not
  damage, unless a live record still reaches them.
- **`ws adopt <path>`** requires the path (`cli/usage`, exit 2, when it is
  missing) and refuses the project directory itself, `ws/adopt-project-root`,
  and a workspace being reclaimed or any path inside one, `ws/reclaiming`. A
  folder that is registered as one workspace and carries the marker of another
  refuses `ws/marker-of-another`. So does a folder that has the marker of a
  workspace whose own folder is still there inside it, `ws/contains-workspace`:
  the workspace would become all of the outer folder. A
  name that reads as a flag (`--foo`, `-m`) is refused, `ws/bad-name`, by
  `ws new` too; a folder called that gets the name without the dashes. On
  Windows it refuses more: see [below](#ws-adopt-and-ws-save-on-windows).
- **`gc`** without `--yes` is a preview: its first line says so, it deletes
  nothing, and its last lines say how much `ckpt gc --yes` would free.
  `--dry-run` explicitly requests that preview. When GC (or a save that
  publishes a pack) meets an existing `objects/pack/<name>.pack` it would
  reuse, it verifies and flushes that file in place first and otherwise
  refuses with `pack/existing-unverified`: `details.reason` says why. For
  `unsynced` the pack verified intact but could not be flushed to disk;
  `details.os_code` and `details.os_error` give the cause. Do not remove that
  pack (it may hold the only copy of older checkpoints' objects): fix the cause
  and run again. Every other reason means the entry is not the pack it claims
  to be; run `verify` and inspect or remove it.
- **`load`** reports `rescue_ref` as `null` (with `rescue_head`) when the
  directory held nothing to rescue. The refusal for an unfinished earlier restore
  (`restore/incomplete-restore-present`, from `load`, `take`, `restore-files`,
  their `--dry-run` too) names the tree that restore was into (`details.root`
  in `--json`), the phase it stopped at, and the head that holds the tree as it
  was (`details.rescue_head`), and says it blocks every restore from this store,
  into any directory, and a `ckpt save` or `ws save` of that directory, of one
  inside it or of one around it, or onto a head the record relies on
  (`save/interrupted-restore-present`, exit 1, nothing captured; a save of
  another directory beside it runs), and `fork`, `overwrite`, `delete`, `undo`, `redo` and a
  pointer-only `load`: `ws/interrupted-restore-present`,
  `head/interrupted-restore-present`, `restore/incomplete-restore-present`), until resolved with `--continue` or `--abort`
  (next section). A restore record that cannot be read — including one larger
  than the 64 MiB `restore-intent` read budget — blocks the same way
  (`restore/intent-unreadable`) with the move-aside steps and is never
  overwritten; raising that role with
  `CHECKPOINT_RS_BUDGET_OVERRIDES="restore-intent=<bytes>"` (see
  [`STORE-FORMAT.md`](STORE-FORMAT.md) §10) lets an existing oversized record
  be read. A restore whose planned record would exceed that 64 MiB limit
  refuses before taking a rescue (`restore/intent-too-large`, `details.bytes`,
  `details.limit`) and changes nothing.
- **A restore that would refuse part way refuses first.** On every platform, a
  `load`, `take` or `restore-files` whose plan already holds a refusal changes
  nothing, `--dry-run` included: it deletes no file, writes none and makes no
  rescue head, and leaves no interrupted restore on record. The case that used
  to delete first is a directory where the checkpoint records a file (`README/`
  holding unsaved files, or `readme/` on Windows):
  `restore/directory-in-the-way`, naming the directory, with exit 1; move or
  remove the directory yourself, then run the restore again (only a whole-tree
  `--abort` may clear a blocking directory that replaced an original file or
  link, as described in the next section). The same goes for
  a delete or a write that now resolves outside the root or inside a protected
  boundary (`restore/link-escape`, `restore/boundary-escape`,
  `restore/write-link-escape`, `restore/write-boundary-escape`), a delete path
  that is now a directory (`restore/unexpected-directory`), a path that cannot
  be measured, and a write under something that is not a directory and that this
  restore does not delete (`fs/type-mismatch`). Every path is named, 20 at most
  in the text and all of them in `--json` (HAZARDS.md H73).
- **Scoped restores.** The live-tree plan and the rescue cover the selected
  paths. For example, `ckpt take main -- path/a` can restore the selected file
  even when a sibling is unreadable. When a filesystem resolves a selected
  name to a different spelling, the restore verifies the spelling before
  capturing it. If it cannot identify the entry, `restore/rescue-name-unproven`
  stops the restore before it changes the destination. Retry using the
  spelling shown by a directory listing.
- **Per-directory case rules (known limit, issue #136).** On Linux ext4,
  f2fs, tmpfs and bcachefs every directory carries its own casefold flag
  (`chattr +F`). A `load`, `restore-files` or `take`, and their `--continue`
  and `--abort`, that would change anything inside a case-insensitive
  directory there (the root included), or inside a directory that cannot be
  checked (one that opens but whose casefold flag cannot be read; one that
  cannot be opened at all fails with its own error), is refused
  `restore/per-dir-casefold-unsupported` (exit 1) before
  anything is rescued, deleted or written. The check runs while the restore
  is planned (`--dry-run` included) and again just before it runs, against
  what it will actually change: a file edited after planning, or a pass that
  rewrites every file after an unconfirmed durability barrier, counts. A
  directory switched to `+F` while the restore runs stops it before the next
  delete, write, chmod or directory removal there (an emptied directory is
  kept instead and reported: a `kept <dir>/ — not removed: …` line, and in
  `--json` the directory moves from the announcement's emptied list to its
  kept list as `{path, reason}`); the rescue is kept. The message names the directory, says
  what was already changed, and how to release an interrupted record by hand
  when its `--continue` and `--abort` are refused for the same reason. Where
  the root's case rule cannot be confirmed (NFS, 9p, an xfs `ascii-ci` or
  overlay volume whose probe had nothing to answer with) the same code
  refuses a change whose name, or one of whose directories, could be one name
  with another path in the checkpoint, on disk (empty directories and special
  files included) or in the selection. Names count as one under the widest
  folding any filesystem applies: case, Unicode normalization (`café` in
  either form), `ß`/`SS`, ligatures (`ﬁ`/`fi`) and dotted `İ`. Its hint
  suggests renaming one spelling or using `take` on fewer paths. Only paths
  the restore changes are judged, so a plan with no changes, or with changes
  elsewhere, is not refused. On such a root each change also lists every
  directory on its path just before it lands and stops if another spelling
  of the name, or of a directory above it, appeared since planning (a
  directory too large to list, more than 1 Mi names, refuses with reason
  `directory-too-large`). A directory on the way that cannot be opened is
  not a case rule: the restore fails with that error under its own code. Whole volumes that are case-insensitive (NTFS,
  FAT, exFAT, SMB) or case-sensitive (btrfs, ext4 without `+F` directories)
  and APFS are not affected.
- **macOS restore destinations.** `load` and `restore-files` require an
  APFS destination, including for `--dry-run`, `--continue` and `--abort`.
  `restore/unsupported-filesystem` (exit 1) names the type reported by the
  destination's held directory, or explains why the type could not be read.
  `details.filesystem` contains the reported type or `null` when unknown.
  This refusal leaves the destination and store untouched, including the
  rescue and restore intent.
- **A file that changes between the rescue and the change is left alone.** Every
  file a `load`, `take` or `restore-files` will delete, overwrite or replace by
  a link is read just before the unlink or the replacing rename, on the open
  file, and compared with what the rescue holds for that path. If its bytes are
  not the rescue's (you saved an edit while the restore ran, or a program wrote
  to it, even through a memory mapping that moves no timestamp), or the rescue
  holds nothing at that path (a file that appeared after the rescue, or one the
  rescue skipped because the current `.ckptignore` ignores it), the restore
  stops before touching it: `restore/changed-after-rescue`, exit 1, naming the
  file and saying that this path was not deleted or overwritten; earlier paths
  may already have been deleted or overwritten. The
  interrupted-restore record stays, and
  `ckpt load|take|restore-files --continue` (or `--abort`) takes a new rescue
  that includes the edit and carries on. On Linux the file is moved to a private
  name (`ckpt-aside-*`) in its own directory before it is read and removed, so a
  program that writes the name in between creates a new file, which is left
  alone; a refused file is put back under its own name, and the message says so;
  if a refusal finds the name taken, the file is kept whole as
  `ckpt-recovered-*` and the message says that and where (it never claims both
  that the file was left alone and that it was moved). What cannot be closed on
  Linux: a program that already holds the file open (or mapped) can still write
  through it in the microseconds between the read and the removal (HAZARDS.md
  H74, H76).
  H101 is a separate, accepted Linux limitation: another same-user process can
  replace the visible `ckpt-aside-*` name before its name-based final unlink.
  Only a hostile program does that, and it could delete the files directly.
  The real CLI reproduction was on the separate reclaim candidate; current
  restore callers share the primitive by source review. No current restore CLI
  reproduction is claimed. A dry run or rescue is not a concurrency safety
  guarantee. For saving and recovery without replacing a working tree, see
  [Supported workflow](SUPPORTED-WORKFLOW.md).
- **Windows.** A restore, `load` or `take` that would delete or overwrite a file
  Windows will not let it (the read-only attribute, or a program holding it open
  without allowing delete) is refused before anything changes, `--dry-run`
  included: `restore/files-blocked`, naming each file and what to do. A
  checkpoint holding a name Windows cannot create (`< > " | ? *`, a control
  character, a reserved device name, a trailing dot or space, `:`) is refused
  whole, `files/names-unwritable-on-windows`, naming every path; `take -- <paths
  that avoid them>` restores the rest.
  A directory the checkpoint spells `Sub` that the tree spells `SUB` is the same
  directory (NTFS folds case): files are matched through it, a restore writes
  into it as the tree spells it and never renames it, and a second restore, like
  `diff`, finds nothing to do (the last component of a name is still compared
  exactly, so `SUB/F.TXT` is replaced by `Sub/f.txt`; HAZARDS.md W17).
  A program that has a file open for WRITING (an editor that is saving, a log
  writer) blocks a restore of that file: the restore opens every file it deletes
  or replaces so that nobody can write it while it is held, so the restore is
  refused before anything changes, `restore/files-blocked`, naming the file
  ("held open by another program (one that is writing to it, or that does not
  allow it to be replaced): close that program"; HAZARDS.md W16, H76). With
  `--json`, `details.files` has every such file with its `why`: `read-only`,
  `held-open`, `denied`, or `no-answer` for a program that Windows asked to let
  go of the file and that had not after 40 seconds, which is one wait for all
  the files together (W41). A program that only reads the file is not in the
  way. A program that opens the file for
  writing after that check makes the restore stop part way with `fs/held-open`,
  which says which kind of open it is: a program that can WRITE to the file
  (`why: writer`), one that is not writing but does not allow the file to be
  replaced or removed (`no-delete`), or both (`writer-and-no-delete`; `unknown`
  if the other program let go before it could be told). The record stays, and the
  same command, or `--continue`, finishes once the program lets go. Close
  programs that are writing into the tree before a restore. Refused as above, before anything
  changes: a program running from the tree (or a DLL it has loaded), and a
  program that does not allow delete. Two cases are refused that Linux, or
  Windows itself, would let through, on purpose, because the check asks for
  write access as well as delete (that is how a running program's image is
  found) and refusing up front is the safe side: a program that allows delete
  but not write is reported held, and a file whose permissions deny this account
  write access (an access-control entry denying write) is reported denied,
  although a replace needs only delete access. Both are `restore/files-blocked`
  (`held open`; `denied delete or write access ... check its permissions`); close
  the program or fix the permissions and run the restore again (HAZARDS.md W2).
- **A write that fails after the old file was deleted** (Windows: the file is
  deleted through the handle it was checked by, and the new one is then renamed
  into the name; a program that holds the staged `write-*.tmp` without allowing
  deletion, or one that creates the name in that instant, or a link that cannot
  be created). The restore stops with `restore/replaced-half-done`, exit 1. It
  says that the old file was removed from disk, that it matched the rescue before
  it was removed so its exact bytes are in the rescue head it names, where the
  new content is waiting (the staged `write-*.tmp`, left in place, complete; for
  a link, the target it was to have), and that `ckpt <verb> --continue` (or
  `--abort`) finishes the job: it takes a new rescue of the tree as it is and
  writes the file again, counting the staged file among the files that are not in
  the checkpoint. If another program created the name in the gap its file is
  left alone, and the message says whether it is the content that was removed;
  `--continue` rescues it before anything replaces it. `detail.reason` is
  `failed` or `name-taken`; `detail.staged` or `detail.link_target` say what
  waits (HAZARDS.md H77). Linux never leaves a name empty after a failure: the
  old file is put back (or kept as `ckpt-recovered-*`), and the message says
  which.
- **`size-report`** suggests `.ckptignore` lines only for directories that look
  like build output (`target/`, `node_modules/`, `dist/`, ...), and says why.

## What `load`, `restore-files` and `take` change

`--dry-run` prints the plan: every file to delete, overwrite, create, and every file
whose content matches but whose **mode** changes (`mode_changes` in `--json`;
`mode_repaired` in the summary of the run). Before anything is changed, the files
that would be deleted or overwritten are saved in a rescue checkpoint, also those
that no checkpoint held.

`--yes` is enough for that. `--confirm-unusual` is asked for as well when the plan

- deletes more than 100 files, or more than 50 MiB;
- deletes more than 10 files, and more than half of what is there;
- deletes files that no checkpoint holds, in another directory than the one the
  checkpoint was made in (`--accept-different-root`);
- replaces files that a save of the directory leaves out now: its `.ckptignore` names
  them, or they are [detected build output](#detected-build-output)
  (`replaces_ignored` in `--json`, each with the pattern that names it);
- cannot tell what a path is, or whether a checkpoint holds it.

A file that the rescue turns out not to hold as it is now is no question of
confirmation: the restore refuses before it changes anything
(`restore/changed-after-rescue`).

Two things in the tree are not looked at, and never written or deleted:

- **What an ignore rule covers**: one saved with the checkpoint, or one in the
  `.ckptignore` that is in the directory now. Where there is none, it is the
  [build output](#detected-build-output) that is detected there, whichever head is current,
  and in a linked Git worktree of the project (Linux and macOS) also what the project's
  `.ckptignore` names. So a directory nobody may read, an odd file name or gigabytes of
  output there do not matter, and an `.env` that was ignored only after the checkpoint was
  made stays. It is not in the rescue either. The plan
  says how many paths are left alone for today's file only (`left_by_current_ignore`
  in `--json`; an ignored directory is one path).
  - The exception is a path where the checkpoint itself has a file, or needs a
    directory. That is written: what is there now is rescued first, and if today's
    file names it, `--confirm-unusual` is asked for. With `*` in `.ckptignore` a
    restore therefore deletes nothing and asks before it replaces anything.
  - `--continue` and `--abort` go by the file that was there when the restore began (or the
    output detected then) as well, also when the restore has replaced it. So a file that the stopped restore
    created at a path it names is left there by `--abort`, except below a path where a
    file was before: there `--abort` removes what still is exactly what the restore
    wrote, puts the file back, and refuses `restore/directory-in-the-way` if anything
    else is there. ckpt 0.1.1 and older refuse such a stopped restore; finish it with
    the version that started it, or a newer one.
  - If the destination `.ckptignore` is unreadable, invalid UTF-8 or contains
    NUL bytes, `restore/ignore-unreadable` stops the restore before any change.
    If the inherited project file has that problem, `ws/policy-unreadable`
    stops the restore.
  - The restore puts the checkpoint's own `.ckptignore` back (or removes it, if the
    checkpoint has none). From then on that is today's file: what it does not name is
    saved by the next `save`, and is a file like any other to the next restore.
  - `diff` goes by the checkpoint's rules alone.
- **A Git worktree inside the project** (see `ckpt save`). A checkpoint made before
  saves left them out may hold files there; they are left alone, and the plan and the
  receipt say how many and where (`inert_by_boundary` in `--json`, with the reason
  `nested-git-worktree:<path>`). So is a directory whose `.git` is neither a directory
  nor a file that Git writes. If the worktree is gone, those files are restored
  as ordinary files. `diff` does not compare them and says so.

## Resolving an interrupted restore: `--continue` and `--abort`

```
ckpt load         --continue | --abort [--dry-run | --yes [--confirm-unusual] [--accept-different-root]]
ckpt take         --continue | --abort [--dry-run | --yes [--confirm-unusual] [--accept-different-root]]
ckpt restore-files --continue | --abort [--dry-run | --yes [--confirm-unusual] [--accept-different-root]]
```

When a `load`, `take` or `restore-files` stops part way (a read-only file, a file
another program holds, a crash, a full disk) it leaves `restore-intent.json` and
every restore verb and the verbs that save a tree or move a head refuse until the
person decides. These are the two answers. ckpt never runs either by itself.

- The flags are on the verb that was interrupted, like `git rebase --continue`;
  the record says which. Another verb's flags are refused
  `restore/wrong-verb-for-record`, naming the right command. They take no
  `<ref>`, paths, `--root` or `--at` (`cli/usage`, exit 2): the record says what
  the restore was moving to and into which directory. Run from anywhere inside
  the project (or with `--store`).
- `--continue` finishes the move to the checkpoint the restore was going to
  (for `load`, also moving the head, which must still name that checkpoint:
  `restore/target-moved`). `--abort` puts the tree back as it was before the
  restore began, from the rescue copy taken then (`pre-load-*`, `pre-take-*`,
  `pre-restore-*`). When the checkpoint has a selection, the intent records it
  and both recovery commands work within that selection. A partial rescue keeps
  its scope when applied directly by `load` or `restore-files`. Preview the
  plan before confirming either command. If the selected paths held nothing
  before a `load` or `restore-files`, abort can remove the files the restore
  planned to write there. A file a take created is named and left because a
  take never deletes. If an interrupted whole-tree `load` or `restore-files` replaced an
  original file or link with a directory before stopping, a whole-tree
  `--abort` rescues and deletes every file or link inside that directory and
  removes any empty directories beneath it — including empty subdirectories
  created after the stop, which hold no file or link bytes — so the original
  file or link can go back. If the directory holds anything `--abort` does not
  delete (ignored, protected, special, or unreadable entries), `--abort`
  refuses `restore/directory-in-the-way` before taking a rescue or changing
  anything.
- Neither replays the old plan. Each plans again from the files as they are now
  and goes through every check of a new restore: the Windows probes
  (`restore/files-blocked`, `--dry-run` included), the measured plan,
  `--yes`, `--confirm-unusual` where it applies, a new rescue head of the tree
  as it is now (so edits made since the stop are saved, never replaced
  silently), and a look at the tree afterwards. The record is released
  (`phase: complete`) only if that look agrees with the plan
  (`restore/outcome-unverified` otherwise). If a resolution stops too, the same
  command, or the other one, picks the record up. `--abort` always goes back to
  the tree before the FIRST restore began.
- Refused, with the reason, the way out and nothing changed: no interrupted
  restore (`restore/nothing-to-resolve`); a record written without the facts
  these need (`restore/record-cannot-be-resolved`, by-hand steps as before); an
  unreadable record (`restore/intent-unreadable`); the checkpoint to move to
  missing or unreadable (`restore/target-missing`, `restore/target-damaged`);
  the rescue copy missing, unreadable or not identified (`restore/rescue-missing`,
  `restore/rescue-damaged`, `restore/rescue-unidentified`, and
  `restore/abort-needs-target` when there was nothing to rescue); a directory that
  is not the one the restore was into (`restore/root-changed`, and
  `restore/root-missing` when it was moved or deleted); a source of which the store
  has lost something, also a file that would not change (`restore/source-unreadable`,
  with every restore); a record that another process changed since
  it was read (`restore/record-changed`).
- The record is not believed on its word. `--abort` puts back the rescue copy only
  if the record's rescue head still exists and leads to it (`restore/rescue-unverified`
  otherwise), and a take's recorded paths are validated like paths typed on the
  command line (`restore/record-scope-invalid`); both refuse before anything changes
  and give the by-hand step below.
- **When the directory is gone, the way out is by hand.** If the directory the
  restore was into was moved, renamed, deleted, or deleted and created again,
  neither flag can act (they act on that directory and no other) and the record
  keeps blocking `ckpt save` and every restore. There is no `--forget` flag: the
  step is yours. Rename `<store>/restore/restore-intent.json` to
  `restore-intent.json.kept` (move it aside; keep it, it names the rescue heads)
  and the store works again. Nothing is deleted by that, and nothing else is
  needed. If the directory was only moved, move it back and run the flag again
  instead. Every refusal that can strand a record (`restore/root-missing`,
  `restore/root-changed`, `restore/rescue-missing`, `restore/rescue-damaged`,
  `restore/rescue-unidentified`, `restore/abort-needs-target`,
  `restore/record-cannot-be-resolved`, and the refusal of `save` and the head
  verbs while the record is open) prints the exact path of the record and says
  which heads hold what: the head named `pre-load-*`, `pre-take-*` or
  `pre-restore-*` in the record holds the tree as it was before the restore
  began; each pass of `--continue` or `--abort` that got as far as its rescue
  left another head holding the tree as it was when that pass began, edits since
  the stop included. After the record is aside, `ckpt restore-files <head>
  --root <dir> --yes` puts any of those back.
- `ckpt ws reclaim` (Linux) refuses a workspace that an interrupted restore was
  into, or that contains the directory it was into: `ws/restore-interrupted-here`
  (the dry run too), naming the record and the commands above. Reclaiming would
  delete the directory the record points at and strand it. A tree already in
  the trash area (quarantined, or a reclaim that stopped after its move) is
  looked at again before it is deleted, at its trash path: a restore pointed
  there with `--root` stops the purge or the resumed reclaim the same way, and
  a record that cannot be read stops it as `ws/cannot-tell`.
- A restore that is running holds the store's restore guard
  (`restore/restore.guard`, an OS lock released when the process ends);
  another restore, a resolution or `save` meanwhile is refused
  `restore/another-restore-running`, which is not an interrupted restore. `save`
  and the head verbs (`fork`, `overwrite`, `delete`, `undo`, `redo`, `ws save`,
  a `load` that only moves the pointer) and `gc --yes` hold the same guard,
  shared, for the whole of their run, so a restore cannot begin in the middle of
  a save or a collection, nor one of them in the middle of a restore. A restore
  waits up to 10 seconds for such a command to end (less, if `--lock-timeout` is
  shorter), and says so after one; another restore it does not wait for. Dry runs
  only look: any number of them can run beside each other and beside a save.
- A resolution that stops after its rescue names that rescue (head and
  checkpoint, and `rescue_head` / `rescue_ref` in `--json` `details`), and
  `--abort` lists every rescue the record keeps. `take --abort` says what it
  puts back and what it leaves: a take never deletes, so the files an aborted
  take created are left and named; into a directory that held nothing there is
  nothing to put back from, and it says so.
- `--json` documents carry `resolution` (`continue` or `abort`); otherwise they
  are the verb's own.


## Help

Destructive-command help names the accepted Linux H101 limitation and H76 residual limits. Ordinary
`ws reclaim` remains an available **experimental legacy executor**, not the
protected broker prototype (archived at git tag archive/prototypes-2026-11-02 in the private archive, not on main). Its fresh and resume plans and completion JSON carry
an additive `safety` object: `availability: "experimental"`,
`implementation: "legacy"`, `concurrent_writers_supported: false`,
`quiescence_verified: false`, `protected_broker: false`, `open_hazards` (`[]`), `accepted_hazards` (`["H101"]`), and
`residual_hazards` (`["H76"]`).
A plan's `verdict: "ok"` means its implemented checks found no blocker; it is
not certification of quiescence or absence of these hazards. Human plans carry
the same warning, in one line: `EXPERIMENTAL: stop programs writing in the tree
first. A write that lands during the delete can be lost, and neither --dry-run
nor the rescue proves none will (H76, H101 in docs/HAZARDS.md).` The JSON
`safety.warning` holds the same text. No bypass or new deletion authority is
introduced.

`ckpt --help` lists the commands. `ckpt help <command>` and `ckpt <command> --help`
print a command's page (usage, flags, examples); `ckpt help ws` describes the
workspace commands, and `ckpt help options` the options every command that opens a
store accepts (`--store`, `--json`, `--lock-timeout`, `--project`).

## Sealed environment values in old stores

Older versions could seal environment values into a checkpoint (its `env` lane)
and re-apply them with `ckpt restore`. No command ever wrote that lane, and this
version does not read it: `ckpt restore`, `--key-file`, `--scopes`, `--lanes`,
`CHECKPOINT_ENV_KEY` and `CHECKPOINT_NO_LEGACY_KEYS` are gone. The files in such
a checkpoint work as in any other. `show` names the lane, `gc` keeps its object
as long as it keeps the checkpoint, and `verify` says once per checkpoint that it
holds sealed values it does not read: that is `cannot-tell` (exit 3), neither
damaged nor intact. ckpt 0.1.1 is the last version that opens the values.

## Corrupt or missing `store.json`

Inside an existing `.checkpoints`, a missing or malformed `store.json` makes
`verify` refuse `verify/damaged-store-config` (exit 1). If the system will not
let `ckpt` read the store (permission denied, an I/O error), `verify` refuses
`verify/store-unreadable` (exit 3) instead. For a missing or malformed file, other
verbs refuse `store/config-unreadable` (exit 3). The refusal identifies the file. Restore
it from a backup or another copy of the store. `init` writes a new config over a store
directory that holds nothing but what a half-finished `init` of its own leaves
(the working directories empty, scratch files in `tmp/`, its own lock files).
Anything else, such as records, heads, objects, a journal, workspaces or an
unknown entry, means a store that already existed, and `init` refuses rather than
write a new config over it. No
refusal ever suggests running `init` to fix a damaged store.

## Usage errors

An unknown command or flag is refused in one short line with a pointer, and
the usage text is not printed. Flags are checked **per command**: a flag the
command does not take (`ckpt heads --state x`; `--head` and `--state` no longer
exist anywhere) is `cli/unknown-flag`, exit 2. An argument that is not valid
UTF-8 is `cli/argument-not-utf8`, exit 2: ckpt takes text arguments only, and
nothing is done.

Write boolean flags on their own (`--yes`, `--dry-run`). An inline value such
as `--yes=false` or `--dry-run=` is `cli/usage`, exit 2. Value-taking flags keep
everything after the first `=` (`--message=a=b` supplies `a=b`). On commands
that take both `--dry-run` and `--yes`, choose one.

```
$ ckpt bogus
REFUSED [cli/unknown-command] unknown command: bogus
hint: run `ckpt --help` to list the commands
$ ckpt load main --dryrun --yes
REFUSED [cli/unknown-flag] unknown flag: --dryrun
hint: did you mean --dry-run? (`ckpt load --help` lists its options)
$ ckpt ws new agent-2 --base origin/main
REFUSED [cli/unknown-flag] unknown flag: --base
hint: did you mean --rev? (`ckpt ws new --help` lists its options)
```

A flag no verb reads is refused rather than ignored, so a misspelt
`--dry-run` can never turn a preview into a real run. The hint suggests the
command's own flag nearest the one typed, only when it is close (about one
edit per three characters, or the same name but for dashes and case), plus a
few names other tools use (`--base` for `--rev`); otherwise it only points to
the command's options. A flag that confirms a deletion or overwrite, overrides
a safety check or refusal, or widens what a command acts on (`--yes`,
`--force`, `--abort`, `--confirm-unusual`, `--accept-different-root`,
`--purge-only`, ...) is never suggested, however close. `ckpt` with no command,
`ckpt help` and `ckpt --help` print the usage and exit 0.

## Plain-text refusals (no `--json`)

One line on stderr, then at most one `hint:` line:

```
REFUSED [head/missing] no head named nope
hint: re-run with --json for the details
```

The structured detail is not printed as text; `--json` carries it. Refusal
lines always go to stderr: `ws/cannot-tell` used to print its `REFUSED` line on
stdout, and now, like every other refusal, prints it on stderr and exits 3. A
refusal that has a loud consequence notice (a ceremony about to overwrite
work) prints it between the two lines.

Verbs that state their consequence before asking for `--yes` print the
measured plan on stdout first, then the refusal: `restore-files` and
`ws reclaim` print their full plan, and `load`, `take`, `overwrite` and `fork`
print the lines a dry run would (`destructive: yes`, `delete: path (N bytes)`,
`overwrite: ...`, `!! UNUSUAL ...`). `undo`/`redo` refusals print the history
to choose from, and `take` refusals the selectors that were not found. Nothing
else is printed on stdout for a refusal.

Text `ckpt diff` doubles literal backslashes and shows control characters as
`\xNN`, including a trailing carriage return as `\x0d`. Hidden Unicode
characters such as U+202E and U+200B use `\u{HEX}`. The same escaping applies
to paths, selectors, and hunk contents, except that a tab inside a hunk line is
printed as a tab so indented files stay readable.

## `--json`

With `--json` and an open reader, stdout holds **exactly one JSON document and
nothing else** for every outcome of every verb, success or refusal. Human text
goes to stderr. The exit code is still set as above.

The one verb that cannot keep this is `ws run`: the command it runs owns
stdout, so no document could be all that stdout holds. `ckpt ws run --json`
is refused (`cli/usage`, exit 2, printed as the envelope below) before
anything runs or is recorded; `ckpt ws list --json` shows the session and
the release afterwards. A `--json` after `--` belongs to the command.

**Success** documents keep the shape each verb has always had (several are
arrays, and the shapes are pinned by the conformance corpus). They do not carry
an `ok` key; the exit code is the success signal. `ckpt help --json` prints
`{"usage": "..."}`.

**Refusal** is one envelope:

```json
{
  "ok": false,
  "code": "head/missing",
  "message": "no head named nope",
  "exit": 1,
  "details": { "name": "nope" }
}
```

- `ok` is `false` and is present on envelopes only.
- `code` is the stable refusal code; branch on this, not on `message`.
- `exit` equals the process exit code.
- `details` is the refusal's whole structured detail (never truncated), `{}`
  when there is none.
- When a verb had already produced its document before it refused (a
  `ws reclaim` plan awaiting `--yes`), that document is `details.document`.

Verdict verbs whose answer is the document itself (`verify`, `prove`,
`ws status`, `ws list`, `ws reclaim --dry-run`) print that document with exit
1 or 3 when the verdict is not a clean yes, and the envelope only when they
refuse outright. Read `exit` and the document's own `state`/`verdict` field.

A script can therefore do:

```sh
out=$(ckpt load main --yes --json 2>/dev/null); rc=$?
case $rc in
  0) ;;                                 # $out is the success document
  1|2|3) code=$(printf %s "$out" | jq -r '.code // empty') ;;
esac
```

## Workspace listing: `ws list --json`

The text listing hides finished workspaces (`reclaimed`, `recycled` and
`removed`) and ends with one line counting them (`9 finished workspace(s)
(reclaimed, recycled or removed) hidden; --all shows them`); `--all` lists them too. The header still
counts every record. `--json` always lists every record, with or without
`--all`.

Each entry in `workspaces` carries `state` (the recorded lifecycle state),
`live` (`path` and `marker` liveness at the recorded path), and `health` (the
one-word summary shown in text listings and UI views):

- For a `ready` workspace (or an unrecognised state from a newer binary),
  `health` reflects `live`: `ok`, `missing`, `not_a_directory`, `unreadable`,
  `marker_missing`, `marker_mismatch`, or `marker_unreadable`.
- For any non-ready lifecycle state, `health` reports that state instead of
  calling the moved or absent path `missing`: `creating`, `reclaiming`,
  `reclaimed`, `quarantined`, `held`, `restoring`, `recycling`, `recycled`,
  `preserved`, `damaged`, or `removed`.

A `removed` workspace is one whose Git worktree is gone (see [`ckpt
protect`](#every-worktree-of-a-project-ckpt-protect)); `recover` has the command
that brings its files back, or `null`. `live.marker` is `by_id` for a worktree that `ckpt
protect` registered: it has no marker, and the id in Git's folder of it is the
record's. That is `ok` for every command but those that delete or reuse a tree.

`other_store` is `null`, or the store of the project that the workspace belongs
to when that is another one (below); the text listing says it under the entry.

## A copied or moved project

A workspace belongs to the project it was made in. The marker in its tree and its
record in the registry name that project's store (`.checkpoints`).

**Copied.** In a copy of a project, or of its `.checkpoints` alone, the records
still lead to the first project's workspaces. While that project is there and has
the workspace, every command in the copy that would change it or run in it refuses
`ws/other-store` and names the first project's store: `ws save`, `release`,
`verify`, `adopt`, `run`, `reclaim`, `restore`. `ws new --recycle-from` does not take
one either. An unfinished `ws new` of the first project is not continued in the copy
(`ws/new-resume-changed`), and `--abandon` there drops only the copy's own record of
it. `ws reclaim --stale` passes such workspaces over with that reason, an automatic
`--recycle` too, and `ws path` prints the path with a note on stderr. Work on them from the first project. In the copy, `ws new` with
another name makes one of its own. What was saved before the copy was made is in
both stores; the refusal has the command that gets the files of a workspace that is
reclaimed, in quarantine, held or being restored.

**Forgetting them.** `ckpt ws forget <name|id>` in the copy drops this store's
record of such a workspace, and `ckpt ws forget --all-foreign` every one. Without
`--yes` they only show what they would do. Nothing else is removed: no tree,
marker, branch, registration, trash or container, nothing in the first project's
store, and here not what was saved of the workspace. An operation that the record
says is unfinished is the first project's and goes on there. The empty lock files of
the workspace in `.checkpoints/workspaces` stay as well, as after
`ws new --abandon`.

- What this store has saved of the workspace is listed with the head it is on and
  the command that gets the files (`kept` in `--json`). With the record gone,
  `ckpt gc` goes by the heads alone: it keeps a workspace rescue until it is 30 days old (`gc_closes_at`, or as
  `retention.workspace_rescue_days` in `store.json` has it), what `ws save` saved
  until its head is deleted (`null`). What is gone with the record is the way to it
  by the workspace's name, and `ws restore` of it here if the first project is
  deleted one day.
- Where a reclaim or a recycle saved the files in several checkpoints of that head,
  it says so with the `ckpt log` command that lists them, because `restore-files` of
  the head gives only the last one (`split_rescue` in `--json`:
  `{checkpoints, said}`; `checkpoints` is empty when the record does not list them).
- A workspace of this project is refused, `ws/own-workspace`, with the command that
  ends it. That is so too after the project was moved.
- When it cannot be told whose it is: `ws/cannot-tell`, exit 3. `--all-foreign`
  passes over that one, and a record that cannot be read, with the reason
  (`passed_over`), drops the others, and exits 3.
- While another command of this store is at work on the workspace: `ws/busy`.

**Moved.** When the store that the workspace names is gone, or is there without
the workspace (a new clone in the old place), the project was moved, and its
commands go on. What is left to do by hand:

- `git worktree repair <workspace>...` in the project, as after every such move.
- The marker in the tree names the old place until the next command that writes
  the workspace's record (`ws save`, `ws release`, `ws run`, `ws adopt`,
  `ws reclaim --move-back`). Run that one from the project: until then `ckpt ws`
  inside the workspace does not find the store, or, where a new project is in the
  old place, goes to the store of that one.
- A `ws new` that was interrupted before the move can only be let go of there
  (`--abandon`) and begun again, and so can a `ws restore`; `ws reclaim` of one that
  was interrupted puts the tree back, because Git cannot read it: repair it and
  reclaim again.

**Cannot be told.** When that store cannot be read, does not answer within ten
seconds, or was on a disk or drive that is not attached, what deletes or moves
something refuses `ws/cannot-tell` (exit 3) and says why: `ws reclaim`, also with
`--move-back`, `ws restore` and `ws new --recycle`. So does the restore of a
workspace that ckpt 0.1.0 reclaimed when another store in its repository has its
record: 0.1.0 did not write down whose it is. `ws forget` drops no such record. Attach the disk and run it again; or, when this is the project that it was
made in, the `ckpt ws adopt` in the message says so. That works in every state. Where
no folder is left to adopt only the record changes (`"action": "claimed"` in
`--json`), and one that is reclaimed is named by its id, since another folder can be
at its path. Do not run it in a copy: both would have the workspace then. In a
project that has no record of the workspace `ws adopt` refuses its folder the same
way: that marker may be a live one. The message has the command that removes it, for
when the project it names is gone for good.

**In containers.** A project that a container mounts under `/mnt`, `/media`,
`/run/media` or `/Volumes`, where the host's path of it is not seen, is used there
through a path that looks like a disk's. Outside the container that path is a disk
that is not attached. What deletes then refuses `ws/cannot-tell` for a workspace
that was made in the container, or that was adopted and used there since: ckpt
cannot tell this from a copy whose first project is on a disk that was unplugged.
The `ckpt ws adopt` in the message settles it until the container is used again.
Mount the project elsewhere, at `/work` say, and it does not come up.

**Both in use.** A workspace has one owner. When the first project was moved and a
copy (a backup, say) put where it was, the workspaces go with the place that they
name: the copy there has them, and the moved project is refused. Move the copy away
and the moved project has them again. A copy of a project that was moved is told
apart by the records, which name the new place from the next command that writes
them (`ws release`, `ws save`). One that was made before any such command is not,
and both have the workspaces: run `ckpt ws adopt <workspace's folder>` in the one
that keeps them before you use the other.

## What `ws status` reads and writes

`ws status` and `ws list --status` compare current file bytes and write nothing
to the store. `save` and `diff` read every file too: no command takes a file's
size and times for its content. Older versions kept a table of those in
`cache/stat-*.bin`; nothing reads or writes it any more, and it may be deleted.

## `.ckptignore`: what a save leaves out

With no `.ckptignore` file, `ckpt save` keeps project data and skips
[detected build output](#detected-build-output). A plain save also keeps
.NET `bin/`, which may contain local settings. Git ignoring a path is
insufficient on its own. For example, a save can include `.env`.

`ckpt init` and `ckpt protect` never write or replace `.ckptignore`. When
a new project has a recognised marker, `init` suggests paths to review.
`init --json` lists them under `suggested_ignore` with `path`, `markers`
and `patterns`. No suggestion takes effect automatically.

| At the root | Paths to review |
|---|---|
| `Cargo.toml` | `/target/` |
| `package.json` | `/node_modules/` |
| `pyproject.toml`, `requirements.txt`, `setup.py` | `/.venv/`, `/__pycache__/` |
| `build.gradle`, `build.gradle.kts` | `/build/`, `/.gradle/` |
| `pom.xml` | `/target/` |
| `*.sln`, `*.csproj`, `*.fsproj`, `*.vbproj` | `/bin/`, `/obj/` |
| `CMakeLists.txt` | `/build/`, `/out/` |

**Review existing rules, including older generated files.** A rule can
exclude tracked edits. For example, `build/` skips
`src/main/java/example/build/Version.java`. Use `/build/` only if the
whole top-level path is disposable. Check any existing `target/`, `bin/`
or `obj/` rules the same way.

A `.ckptignore` at the root replaces automatic detection. An empty file
turns it off without excluding anything. A workspace can have its own
rules as described below. A save ignores rules in subdirectories and
always skips `.git`, `.jj`, `.sl` and the store itself.

Save the file as UTF-8 text without NUL bytes. A leading UTF-8 byte order
mark is skipped before parsing the first rule. A malformed file stops
plain capture with `files/ignore-encoding`. An unreadable workspace
or inherited project file blocks workspace saves and reclaim. Workspace
status reports `cannot_tell`. A restore refuses an unreadable destination
file with `restore/ignore-unreadable` or an unreadable inherited file
with `ws/policy-unreadable`.

One pattern per line. Leading and trailing whitespace is trimmed, and blank
lines and lines starting with `#` are skipped. **It is not gitignore:**

- A pattern names a path and everything beneath it, at any depth: `build`
  matches `build`, `src/build` and `src/build/out.o`, but not `builder`. This
  holds with a slash inside too: `docs/api` also matches `site/docs/api`.
- A leading `/` anchors the pattern to the project root: `/build` matches
  `build` but not `src/build`.
- A trailing `/` changes nothing: `logs/` also matches a *file* named `logs`.
- `*` matches any run of characters within one name (`*.log`, `src/*.rs`),
  never crossing `/`. `**` matches across `/` as well, even inside a name:
  `a**b` matches `a/x/b`. `**/tmp` does not match a `tmp` at the root.
- `*`, `**`, unanchored prefixes and descendant matching all cross line
  terminators (`\n`, `\r`, U+2028, U+2029) in file and directory names, so a
  directory pruned on capture and a path checked on restore always agree.
- Every other character is literal, so `?`, `[...]` and `\` are not wildcards
  or escapes; `x[1]` matches only a name spelled `x[1]`.
- There is no negation: `!keep` matches a path named `!keep`, and nothing can
  bring an ignored path back.
- Matching is case-sensitive on every platform.

```
# .ckptignore
/target/
/node_modules/
*.log
/scratch
```

`ckpt size-report` shows what takes the space and suggests root-anchored lines
for top-level directories that look like build output.

## Which `.ckptignore` a workspace uses

`ws status`, `ws save`, `ws reclaim`, `ws new --recycle` and `ws list
--status` all resolve the policy the same way, once per operation, and print
it:

```
policy: /work/app/.ckptignore (inherited from project)
```

1. the tree's own `.ckptignore`, if the file exists (an empty file means
   "ignore nothing", and also turns detection off);
2. else the project's `.ckptignore`, at the project root. The store does not
   record a path, so the root is the parent of a store named `.checkpoints`
   (what `ckpt init` creates), confirmed against the store: the project's
   head must have been saved from that very directory. That is the current head,
   or, while that is a workspace's or a safety head (`pre-load-*`), `main`, or
   else the other head that was updated last. A store with
   no saved project, or one copied beside some other file, does not lend it;
   `policy: none (...)` says why. Such a root might hold a `.ckptignore`
   (an empty one opts out of detection), so build output is not detected
   either, and everything is saved;
3. else, when it is known that no `.ckptignore` applies (the project root
   is confirmed and has none, or the tree is the project root), the build
   output ckpt detects in the tree (below);
4. else none, and a warning when the tree holds toolchain output (a
   `Cargo.toml` and a `target/`, a `package.json` and `node_modules/`, ...)
   that would be saved as project data.

### Detected build output

`.gitignore` is not the policy: it lists `.env`, secrets, IDE state,
`.claude/` and notes, which a reclaim would then delete unsaved. Instead, with
no `.ckptignore` in the tree or at the project root, ckpt recognises build
output itself. A directory is build output only when all of these hold:

- git ignores the directory itself: `git ls-files --others --ignored
  --exclude-standard --directory` lists it (or a directory above it) and
  `git check-ignore` confirms it. Both run in the tree, so they read its
  `.gitignore` files, the repository's `info/exclude` (shared by linked
  worktrees) and your `core.excludesFile`. A directory holding a tracked file
  is not ignored;
- it, and every directory above it in the tree, is a real directory: not a
  link, junction or other reparse point. The fingerprint is a regular file;
- neither it nor anything below it is version-control metadata (`.git`,
  `.jj`, `.sl`, `.hg`, `.svn`, ..., a bare repository, a Checkpoints store)
  or a workspace marker: a repository's working files are never build
  output, whatever marks its directory;
- it carries a toolchain fingerprint:

| Toolchain | Directory | Fingerprint |
|---|---|---|
| Cargo, and any cache | any name | `CACHEDIR.TAG` beginning with the [Cache Directory Tagging](https://bford.info/cachedir/) signature |
| Node | `node_modules/` | `package.json` beside it |
| .NET | `obj/` | `project.assets.json` in it and a `*.csproj`, `*.fsproj` or `*.vbproj` beside it |
| .NET | `bin/` | the same project file beside it and its `obj/project.assets.json` |
| CMake | any name | `CMakeCache.txt` beginning with `# This is the CMakeCache file.` |
| Python | any name | `pyvenv.cfg` with a `home` key |

Gradle's `build/` and Maven's `target/` are not detected: neither tool writes
a file that marks the directory as its own. Old-style .NET projects (no
`project.assets.json`) are not detected either. Write a `.ckptignore` for
those.

Nested roots count (`packages/*/node_modules`, `src/Foo/obj`). Nothing below
a repository or below a detected root is looked for. Below an ignored
directory with no fingerprint, ckpt looks up to 3 levels down (Visual
Studio's CMake builds sit at `out/build/<preset>`), and no link or junction is
followed. Each root becomes an anchored pattern (`/src/Foo/obj`), matched
exactly as a `.ckptignore` line is. Detection looks at no more than 2,000,000
directories and entries in all (a root's whole subtree is looked through for a
repository). When git is missing or fails, the tree is not in a repository,
a directory cannot be read or the budget runs out, that output is not
detected: it is project data, saved.

```
policy: auto-detected build output (3 roots)
  /node_modules  (package.json beside it)
  /src/App/obj  (project.assets.json, App.csproj beside it)
  /target  (CACHEDIR.TAG)
```

Every check that applies to a `.ckptignore` root applies unchanged: a
tracked file modified, or an untracked file git does not ignore, under a root
refuses; so does a repository nested in one; and the same policy drives the
rescue, the measurement and the delete
([HAZARDS.md](HAZARDS.md#workspace-reclaim) H202). A stale reclaim frees the
detected output when it quarantines the tree, fingerprints included; from
then on it judges by the policy the rescue was made under, ignoring nothing,
so anything that appeared where the output was holds the tree at the purge,
and is saved before it is deleted when a purge's delete stopped and is run
again. A directory that a
toolchain marked is build output by this rule even if you keep real work in
it; the plan lists every root before `--yes`, and a `.ckptignore` (even an
empty one) turns detection off.

An ignore file that exists but cannot be read is never an empty policy:
`ws status` reports cannot tell (exit 3) and `ws save`/`ws reclaim` refuse.
In `--json` documents the same facts are the `policy` object (`source`:
`tree`, `project`, `auto` or `none`; `file`, `inherited`, `hash`, `patterns`,
`roots`, `note`, `warning`). Each of `roots` is `{path, kind, fingerprint}`,
`kind` one of `cachedir-tag`, `node`, `dotnet-obj`, `dotnet-bin`, `cmake`,
`python-venv`; it is empty unless `source` is `auto`. The registry's
`policy_hash` is the SHA-256 of the effective file. Files starting with a
UTF-8 byte order mark use `bom-sha256:` before the digest so an older
quarantine cannot silently switch how it interprets the first rule.
For detected output, `auto-sha256:` precedes the SHA-256 of
`# ckpt auto-detected build output, v1` and then each pattern, one per line.
A reclaim refuses (`ws/policy-changed`) if
the policy differs from the one its plan showed, or, when resumed, from the one
recorded when it began.

## Agent sessions on Linux

[Agent sessions](AGENT-SESSIONS.md) use the same private state as build
claims. All forms accept `--json`.

- `agent` prints the bundled instructions without reading the project
  or account. With `--json`, the fields are `schema`, `action`,
  `executable` and `instructions`.
- `agent run [--register] [--task <text>] [<checkout>] -- <command> [args...]`
  wraps one foreground job. Use `--json` before `--` for a receipt with
  `exit_code`, `release_pending` and `pending_reason`. Child output then
  goes to stderr. Run and start both accept `--agent` and `--target`,
  recognize approved Cargo environment paths, and report `target_source`.
  `--register` persists the project even if the command fails to launch.
  On either command, `--allocate` overrides the Cargo environment and
  selects an isolated target from the configured parent or private cache.
  `target_source` reports `allocated` or `reused`. With no flag, a configured
  parent applies only when there is no assigned target. `--no-allocate`
  skips the default for one job.
- `agent start [--register] --task <text> [--agent <name>] [--target <dir>] [<checkout>]`
  returns `session.session_id`, `env`, Git evidence, `status_argv` and
  `finish_argv`. These argument arrays use the running executable's path
  when available, so they work without a PATH change.
- `agent status [<id>]` inspects one session. `agent list` lists sessions.
- `agent finish [<id>]` ends this session and its optional build claim.
  Automation must pass the ID or set `CKPT_AGENT_SESSION`. A terminal
  can confirm the current session. Finish does not release a workspace.

## Coordinating external Cargo builds on Linux

See [agent setup and the verdict table](AGENT-BUILDS.md). Each command
accepts `--json` and returns schema 1 with an `action`.

- `builds add <project> <parent>` and `builds remove <parent>` report
  `changed`. Use the registered main checkout and a real external parent.
  On add, `--allocate` designates a default parent for the project.
  `--no-allocate` turns off the default without forgetting the parent.
  Both add and list report `allocate`.
- `builds list` reads `roots` and the last `claims` from private
  `$XDG_STATE_HOME/ckpt/builds.json`. The default base is
  `~/.local/state`. Records include local paths and agent labels.
- `builds claim <checkout> <target> <agent>` returns `claim.claim_id`.
  `builds release <claim-id>` returns the updated claim.
  `builds run <checkout> <target> <agent> -- <command> [args...]` handles
  both steps. Pass `--json` before `--` to reserve stdout for the JSON
  receipt. Inspect `exit_code` for the child's result and
  `release_pending` for a claim that still needs review.
- `builds scan [--idle <age>] [--sudo-scan]` reports `targets`, `errors`,
  `incomplete`, `groups`, `allocated_bytes` and `review_bytes`. Rows give
  project, path, agent, checkout, timestamps, Cargo evidence, process
  evidence, sizes, verdict and reason. Exit 3 indicates partial results.
  Registration changes during inspection invalidate the observations.
- `builds plan <target> [--idle <age>] [--sudo-scan]` checks a released
  target and returns a build-specific `selection` and `apply_argv`.
  `builds apply <target> <id> --yes` rechecks with the same options and
  archives eligible files. See [recovery and limits](BUILD-RECLAIM.md).

## Finding saved files and handing off an agent session on Linux

- [`ckpt find`](FIND.md) searches file names in checkpoint, rescue, action
  and archive manifests. Use the returned `recovery_argv` to recover into a
  new directory after checking the match.
- [`ckpt agent handoff`](AGENT-SESSIONS.md#pass-a-job-to-the-next-agent)
  reports ownership and explicitly recorded actions without ending the job.
- `materialize --exact-id` refuses a reference that resolves to a different
  ID. Recovery arguments from `find` use it for project saves.

## Project registration and cleanup on Linux

[The cleanup guide](CLEANUP-PLAN.md) covers the commands, estimates,
handoff and recovery. They use the default store under each main checkout.
`--store` does not apply to these commands. All noninteractive forms accept
`--json`.

[Headless inventory](CLEANUP-PLAN.md#headless-linux) is separate from a live
preview. All these commands support `--json`.

- `cleanup scan [--fresh] [--idle <age>] [--sudo-scan]` refreshes the
  registered projects' private report. `cleanup status` reads it offline.
  Both report schema 1, `inspected_at`, `finished_at`, `age_seconds`,
  `timer_installed`, `incomplete`, `stale`, `inspected`, `reused`, `projects`,
  `worktrees` and `totals`. Exit 3 includes usable partial or stale data.
  Exit 1 with `cleanup/no-report` calls for an initial or replacement scan.
  Rows include `observed_at`, `reused`, `recommendation` (output, archive,
  quarantine, review or keep), `input_bytes`, `verdict` and reason codes.
  Never treat a saved recommendation as a selection ID.
  When build parents are registered, `builds` holds a separate external
  inventory with no selection IDs. A changed registration or claim can
  leave this section stale while worktree observations remain available.
  Project rows include history and archive receipt counts where known.
- `cleanup --auto [--sudo-scan]` enables the read-only scan timer.
  `cleanup off` removes it. Both return `timer` and unit `files`.
- `cleanup policy <project> --idle <age>` previews a
  [recorded-release rule](CLEANUP-PLAN.md#optional-quarantine-policy).
  It requires at least 24 hours and accepts `--sudo-scan`. Inspect `matches`
  and `incomplete`. With `--yes`, a nonempty eligible set returns the
  ordinary apply document with `policy: true`. An incomplete project
  returns 3 without applying anything.
- `cleanup recover <archive-dir> <new-directory>` recovers verified
  executables. It returns `archive`, `worktree`, `destination`, `files`
  and `original_bytes`. History lists available receipts in each project's
  `archives`. A complete receipt includes `recovery_argv`. Verification of
  gzip members happens during recovery.

`ckpt cleanup -i [<dir>...]` (also `--interactive`) is a
[terminal reviewer](CLEANUP-PLAN.md#review-worktrees-in-the-terminal).
It accepts `--idle`, `--sudo-scan` and either `--output-only` or `--archive-output`. Combining it with a subcommand,
`--json`, `--root`, `--handoff` or `--yes` is a usage error, as is redirecting
standard input or output. Quitting an incomplete preview returns 3.
After confirmation the usual apply results and exit codes apply.

Use `--output-only` on both preview and apply for in-place cache removal.
It creates no rescue and leaves the worktree in place. History alone accepts
`--find <text>` to filter recovery records. Preview responses include
`recommended` on each row, a `recommended_count`, groups of `blockers`
and `custom_excluded_bytes` separate from detected output. Blockers can
overlap. Apply returns `filesystems` with measured `available_before`,
`available_after` and signed `change_bytes` (null for unknown). Concurrent
activity affects these readings. Output-only success is `output_removed`.

Use `--archive-output` on both preview and apply to [archive individual
build artifacts](CLEANUP-PLAN.md#archive-individual-build-artifacts).
Check `archive_output`, `evidence.archive_files` and
`evidence.archive_input_bytes`. The total `selectable_archive_input_bytes`
counts allocated input blocks before compression. The project field
`archive_directory` names the private archive root in this mode and in
history when it exists. Successful actions return `output_archived` and
an `archive` object matching the stored manifest. Each file includes
`source`, `gzip`, `sha256`, `mode` and sizes. Use `recovery_argv` with a
fresh destination. Schema 1 also includes `unpack_argv` for a private
copy. Schema 2 uses flat member names for detected artifacts. The original worktree is never the unpack
destination. The archive location is bound to the selection. Use the
same state directory when reviewing, applying and looking up archives.

On Linux an optional `--context <absolute-file>` for plan, interactive
review, recommend and apply supplies [session and pull request observations](CLEANUP-PLAN.md#agent-and-pull-request-context)
for one project. Each plan row reports `agent`, `session_state` and
`pull_requests`. External observations cannot authorize a cleanup.

Clients should use the commands below. Display the reported estimates and
reasons. Keep the opaque selection ID with each row across sorting and
filtering. Discard selections on refresh. Ask for explicit owner consent
when required and use a separate final confirmation. Pass only the chosen
IDs to apply. Use the same project scope and options as the preview.
For explicit paths spanning several projects, group IDs by project and
use `--root` for each group. Present partial results even on a nonzero exit.

- `projects add <dir>...`, `projects [list]` and `projects remove <dir>...`
  return schema 1, the action, a changed count and project rows. Add and
  remove report only changes. List returns 3 for unverifiable entries.
- `cleanup [plan] [<dir>...]` returns schema 1, `action`, `inspected_at`,
  `incomplete`, `idle_seconds`, `projects`, `worktrees`, `counts`, `totals` and
  `filesystems`. Each worktree has `assessment`, `verdict`, `reasons`
  and a nullable `selection`. Use `evidence` when available. A missing
  measurement means unknown. Exit 3 reports partial results.
- `cleanup apply <id>... --yes` rechecks the selections. Include
  `--handoff` when required. Use the preview's idle age and scan mode.
  A stale or ambiguous selection refuses the batch with `cleanup/changed`
  before any write. A missing handoff gives `cleanup/handoff-required`.
  Once execution starts, inspect `actions` even on failure. A successful
  quarantine row has `result` equal to `quarantined`, a verification receipt and
  recovery arguments. A stopped row includes a code and message.
- `cleanup history [<dir>...]` reads the registry. Its `receipts` may
  include `move_back_argv`, `restore_preview_argv` and `recovery_argv`.
  Treat these as argument arrays. Never pass them through a shell.
  History can also return 3 for incomplete results.

## Every worktree of a project: `ckpt protect`

`git worktree remove` deletes files that Git ignores, `.env` too, without a word, and
apps that make worktrees for agents remove them by themselves. `ckpt protect` finds
every linked worktree of a repository, whoever made it, and saves it. Linux only
(macOS and Windows refuse it).

```text
ckpt protect                       set the project up, then do one run
ckpt protect --run [--path <dir>]  one run, or a look at one worktree
ckpt protect status                what is protected, and what is not
ckpt protect status --verify       also read back each up-to-date save
ckpt protect --keep-removed <n>    days that the saves of a removed worktree are kept, or never
ckpt protect --auto                let systemd do a run every 2 minutes
ckpt protect off                   end that
```

**Older stores.** Protection writes require schema 3.0. On an older store
`protect/upgrade-required` stops setup, runs, timer installation and retention
changes. You can still check status and turn the timer off. Stop all writers,
back up the store and update all copies of both binaries before running
[`ckpt upgrade`](UPGRADING.md). Preview it with `ckpt upgrade --dry-run`.

**Setting up** is `ckpt protect` in the project's own folder. It prints what it will
change, and then does it: a store if there is none; the line that hides the store from
Git; and one `ckpt save` of the project if it was never saved. Again is harmless. A new
store has mode 0700 from the
first moment. The mode of one that is there is never changed: if it lets other accounts in,
that is said, with the command that closes it. The store is the `.checkpoints` of the
project's own folder (else `protect/store-elsewhere`: one in a worktree would go with it). Setting up refuses in a subfolder or a
linked worktree (`protect/not-the-project`), in a home folder (`protect/home`), outside Git
(`protect/no-git`), and in a bare repository (`protect/bare`), where `ckpt init` and
`ckpt save` in the folder above the worktrees do the same, and then `ckpt protect --run
--store <that store>`. In a worktree of a bare repository or of a submodule `--store` is
needed each time. Everywhere else the store is the one in the folder of the main worktree.

**What is saved** is everything but what [the workspace's policy](#which-ckptignore-a-workspace-uses)
names: `target/`, `node_modules/` and a virtual environment that Git ignores are
[detected](#detected-build-output). A `.ckptignore` turns that off, in every worktree without
one of its own. Setup leaves existing rules alone. Gradle and Maven output
normally stays in the save unless an explicit rule excludes it.

**A run** compares `git worktree list` with the registry:

- A new worktree is registered, as `ws adopt` does it, but with nothing written into the
  worktree: a file that came while Git deletes it would make `git worktree remove` fail.
  What says which workspace it is is `ckpt-id` in Git's folder of the worktree
  (`.git/worktrees/<name>/`). `ws reclaim` and `ws new --recycle` want the marker as well:
  `ckpt ws adopt <path>` writes it.
- A moved one is followed. One made at the path of an old one is a new workspace, and never
  goes on with the old one's saves. Nor does one that has only a copy of an id: another
  folder of Git's is another worktree, also when the first one is gone.
- One that Git no longer has becomes `removed`, with the `ckpt materialize` command that
  brings its files back, and a `ckpt log` that lists its earlier saves: the last can have
  been made while the worktree was being deleted, and then has only a part of it. One
  that Git still has, but whose folder is not there (deleted by hand, on a disk that is
  not attached), is not `removed`.
- One that may be the workspace of another store, which cannot be looked at now, is not
  protected (`ws/cannot-tell`), and nothing of it is changed: `ws adopt` says that it is
  this project's.
- Then each worktree in which something changed since its last save is saved, as `ws save`
  does it, but without a row in the journal (below). A look at change times (`ctime`), sizes and inodes decides that, without what the
  last save left out by a rule. A modified time that a program set back hides nothing from
  it. What a save leaves out is found out again for each look, and if that is something else
  than for the last save, or ckpt is another one, the worktree is saved. A look can miss a
  write through a memory mapping, and a change time that was set back with the machine's
  clock. So each worktree is also saved once a day when something in it changed this week,
  else once a week.

What could not be saved is `NOT PROTECTED` with the reason, on stderr (exit 1), and the
others are saved all the same. A released worktree is saved too: it may be reclaimed, but what changes
in it is not to be lost, and the release stands. One that a reclaim or another `ckpt ws`
command is at work on is left to that one, and a reclaim that meets a run at a worktree
refuses `ws/busy`. `ws reclaim --stale` skips one that a run saved after it was judged
(`ws/stale-changed`). A damaged `ckpt-id` is "cannot be told", and only of its own worktree. A second run at
the same time refuses `protect/busy`. No Git hook and no lock on a worktree is used, and
nothing is deleted.

**`status`** reports a worktree as **up to date** when the same checks detect
no changes since its last save (`state: "protected"` in JSON). It can miss the
changes described above. It saves nothing and does no integrity check of the
stored files. After `ws restore`, a matching restored directory and marker
identify the last save, but status reports **restored, awaiting first scan**
until `ckpt protect --run` checks the new Git registration. If a replacement
has the old marker or Git ID, an automatic run refuses to attach it to the
restored workspace (`protect/restored-tree-changed`). Inspect it before
manual adoption. A path alone cannot identify a workspace.
Status waits for no other `status` and stops none. A reclaim that begins while `status`
looks at a released worktree refuses `ws/busy`. It also says what a save has not (sockets,
other disks, worktrees in it that are not protected themselves), and when a detached HEAD has commits
that no branch or tag has: ckpt saves files, not commits. Of the removed worktrees it shows
the newest five; `--json` has all.

**`status --verify`** also reads back the exact checkpoint reported for each
up-to-date linked worktree. A failed read makes that row `not_protected` with
a reason. Changed, busy and unscanned worktrees get no verification. Exit 1
means at least one linked worktree could not be verified or the command
refused. Removed trees and the main checkout are outside this check.
For a store-wide check use `ckpt verify`.

Each current worktree in a status or run JSON report has `verification`
(`not_checked`, `verified` or `failed`). Only success during this invocation
sets `verified_at` to a UTC timestamp. Otherwise it is `null`. No result is
cached or used to authorize deletion. Reclaim checks the rescue again.

**`--auto`: every 2 minutes, by itself.** Nothing repeats a run until this is asked for. It
writes a `.timer` and a `.service`, `ckpt-protect-<16 hex digits>`, to
`~/.config/systemd/user/` (`$XDG_CONFIG_HOME`), shows both, and starts the timer as `systemctl
--user enable --now` does. The digits are of the store's path, so a project has one timer
however it is reached, and a copy of the project has none until it asks. A run has the lowest
priority for processor and disk; while one is at work no other begins; one that takes an hour
is stopped. `ckpt protect off` stops the timer and deletes both files. Every save stays.

- The timer stops when you log out, unless `loginctl enable-linger` is set, and goes on at the
  next login. After a sleep it catches up with one run.
- When the project's folder is not there, no run begins, and they go on once it is back. The
  timer of a project that was deleted or moved stays, and `status` in any project names it:
  `ckpt protect off --store <its store>`, which needs no folder.
- It runs the ckpt that wrote it, by its name in `PATH` where it has one. An update in the same
  place is used from then on. If that file is moved or deleted no run can start, and `--auto`
  from the new place mends it.
- A file that is not as ckpt wrote it (each has a checksum of its rest) is never written over
  (`protect/auto-edited`) or deleted: `off` stops the timer, and names it. For changes of your
  own use `systemctl --user edit`, which writes beside it. When the folder of units is not
  there, `off` stops the timer and touches no file.
- Without a systemd of your account that answers (a container, `sudo`, some `ssh` sessions)
  `--auto` refuses (`protect/no-timer`), as when anything else fails, and says what is left of
  it. So does `off` when it cannot be told that the timer stopped. Only one of them is at work
  at a time. A path that a unit file cannot hold is refused (`protect/auto-path`), and so is a
  store in a folder that is in no repository, beside bare ones (`protect/bare`), for it can be
  that of several.

The first line of `status` says whether runs come by themselves (`by_itself` and, in words,
`by_itself_said` in `--json`; `null`: it cannot be told). It goes by when a run over all
worktrees last ended that saved one, or had none to save (`last_run_at`), one by hand too. With
the timer on and no such run in the last 10 minutes it says `NO FULL RUN SAVED A WORKTREE SINCE`
when, and names the `journalctl` command that shows why: a full disk, a ckpt that is gone, a run
that hangs, a worktree that cannot be read. For two minutes after a sleep that is normal.

**`undo` and the runs.** What a run saves is on the workspace's head and in `ckpt log`, but
not in the journal, so `ckpt undo` is about the last thing that a person did, however many
runs came since. Where that moved, made or deleted a workspace's head and a run has saved
onto it since, `undo` and `redo` leave that head where it is, with every rescue head that the
same command made for it. They say so, with the checkpoint that it would have gone to (action
`kept` in the `receipt`), and the next `undo --escalate` goes on from there. A workspace's
head that is gone since, closed by `gc` or deleted, is not made again (action `absent`).
`redo` makes one only if the `undo` before it deleted it.

ckpt 0.1.1 refuses schema 3.0. Earlier development builds could save worktrees
automatically in a store that 0.1.1 still opens. Its `undo` can move or delete
those heads and leave their saves open to garbage collection. Stop all older
writers and [upgrade](UPGRADING.md) before resuming protection on such a store.

**A save meanwhile.** If the head gets another save while a run or `ws save` reads the
files, what was read can be older: it is read again, and the second time `head/moved` is
refused and nothing is saved. A `ws save` that a reclaim or a recycle of the workspace overtook
saves nothing (`ws/not-ready`).

**How long the saves of a removed worktree are kept.** 90 days from when a run noted that Git no
longer has it, or as `ckpt protect --keep-removed <days|never>` says (1 to 36500 days;
`retention.removed_worktree_days` in `store.json`). `status` says what is in force
(`keep_removed_days` in `--json`, `null`: for ever). After that `ckpt gc --yes` closes every
head with saves of it and drops its record; nothing runs that by itself. `ckpt gc` names each
such worktree first, with its path, branch, day of removal and day of the last save, and the
`ckpt fork` that keeps its saves (`removed_worktrees` in `--json`). Saves of a project that was
moved or copied after the removal do not expire, nor do those of a bare repository's or a
submodule's worktrees. The others are kept too when anything cannot be told or speaks against
it: the worktree is back; its disk is not attached; a worktree that Git has got no id yet (the
next run gives it one); the clock was wrong when the removal was noted; or one of its heads was
changed or saved on since, or is promoted, current or needed by an open restore. The files of a
save go once nothing else reaches it: undo history reaches each that was made by hand for 90
days, and those of the last ten commands always. What the runs saved is not in it.

A removed worktree that comes back with Git's folder of it, from a backup say, goes on as the
same workspace, unless another one has its name by now: then it is a new one.

**Inside a worktree** `ckpt ws status` and `ckpt ws save .` are of that workspace, and `ckpt
save`, `log`, `diff` and the others name the command for it.

**Not covered.** Removing a worktree loses edits since its last successful save.
The timer interval gives no bound on that gap. Stop writers and run
`ckpt protect --run` before removal. The project's own folder is saved by `ckpt save`. A worktree that ckpt 0.1.1 or older registered, and that was gone before the
first run, stays `missing`: nothing says which one it was.

## Stale workspaces: `ws release` and `ws reclaim --stale`

The agent-box reclaim ([HAZARDS.md](HAZARDS.md#agent-box-reclaim-ws-reclaim---stale-the-v1-safety-model)).

**Staged changes block whole-tree reclaim.** A Git index can contain a
different draft from both HEAD and the working file. The rescue only stores
working files. Review `git diff --cached` and preserve the staged version in
Git before retrying (`ws/reclaim-staged`). A busy or unreadable index blocks
reclaim too (`ws/vcs-unknown`). This applies to manual and stale reclaim,
including a retry after interruption. Reclaim never unstages files for you.

`ckpt ws release <workspace>` records `released_at` in a ready workspace's
registry record: the agent or person that owns it is done with it. `--undo`
removes it. Any other state refuses with `ws/not-ready`. A record written by
an older binary has no `released_at` and reads as not released.

On macOS, release and undo write only the APFS store's workspace registry.
Git worktree locks stay in place. macOS cannot establish whether an imported
systemd session ended, so undo keeps the session and sets its `keep` field.
The JSON listing and undo receipt report `session_state: "unknown"` when
such a session is present.

On Windows a session that `ckpt ws run` recorded in an earlier boot of this
machine, its runner shown gone, cannot be told ended (a copy of the machine
with the same installation id could share the store). A plain `ws release`
takes your word for it: it clears the session in the same update that
records the release, and says "the session recorded by `ckpt ws run` in an
earlier boot of this machine (…) was cleared on your say-so"
(`session_cleared` in the receipt names it). `ws release --undo` keeps the
workspace and clears only a session shown to have ended in this boot, never
an earlier boot's or one whose end cannot be told; it says how to clear one.
Either form clears a session shown to have ended (on Windows the record is
schema 1 again, and nothing is left to read as an earlier boot's after a
restart). A refusal (`ws/not-ready`) changes nothing, the session included.
Any other session whose end cannot be told (another installation's,
Linux's, one whose runner cannot be asked about) is left as it is.

### Review and purge specific quarantines on Linux

First review the due workspaces. Adding `--grace 7d` to this preview asks
for at least seven days from the start of each quarantine, even if the
recorded due date is earlier. A shorter age never advances a recorded
deadline. This additional limit only applies to this invocation.

```sh
ckpt ws reclaim --stale --purge-only --dry-run --grace 7d
ckpt ws reclaim --stale --purge-only --pick ID1,ID2 --grace 7d --dry-run
ckpt ws reclaim --stale --purge-only --pick ID1,ID2 --grace 7d --yes
```

Replace the placeholders with full selection IDs printed beside due
quarantines. With `--json` use `workspaces[].purge_selection` or inspect
the individual `purge_argv` array before running it. **Keep `--pick` when
adding `--yes`. Omitting it authorizes a store-wide purge.** A selected
run without `--yes` is read-only.

Each ID identifies the store and that specific quarantine record, including
the rescue and deadline. Use the same optional minimum age for preview and
apply. A missing or stale ID refuses the set before any purge starts.
Held, pending and interrupted operations have no selection ID. The
store-wide command can also resume interrupted purges.

After checking the set, each selected purge independently rechecks the record
under its lock and runs the usual activity, rescue and content checks. A
later failure does not roll back an earlier purge. A selected run returns
exit 3 if any requested purge was refused or held. Inspect `actions` and
run a fresh preview before retrying. Purging ends the move-back option.
The rescue remains subject to the existing retention policy.

### Store-wide stale reclaim

`ckpt ws reclaim --stale --dry-run` judges every registered workspace and
writes nothing. Each row's `verdict` is `candidate`, `skip`, `cannot_tell`,
or, for a workspace a stale reclaim already took, `quarantined` (waiting),
`due` (its grace has passed) or `held`. A ready workspace is a candidate
only when none of these apply:

- `stale/not-ready`, `stale/not-present`: not a ready workspace with its tree
  and marker in place;
- `stale/not-released`: `--released-only` and no `ws release`;
- `stale/recent-change`: an entry's change time (`ctime`) is newer than
  `--idle` (default `24h`; `30s`, `90m`, `7d` are other ages). The marker
  `ws adopt` wrote, and the root change it caused, do not count;
- `stale/in-use`: a process of the user has its current directory, its root,
  an open file or a memory mapping under the tree (listed in `holders`);
- `stale/foreign-owned`: an entry is owned by another account;
- `stale/unreadable`, `stale/process-unreadable`,
  `stale/process-scan-unavailable`, `stale/sudo-scan-failed` (cannot tell):
  an entry, or one of the user's processes, could not be looked at. A process
  that marks itself not dumpable (`ssh-agent`, `systemd --user`, Codex) cannot
  be inspected without privilege and is listed in `uninspectable` (ckpt looks
  again for up to two seconds while each of them began less than ten seconds
  before it, as a `sudo` that is over soon did);
  `--sudo-scan` runs the read-only `ckpt-holder-scan` helper through
  `/usr/bin/sudo -n`. It requires a trusted helper at
  `/usr/local/libexec/ckpt-holder-scan` or at the absolute path in
  `CKPT_HOLDER_SCAN` (see "Installing the holder-scan helper"). If the helper
  is missing, the scan stays cannot tell. The `stale/process-unreadable`
  message names the processes and what to run. When such processes kept a
  verdict open, or stopped a quarantine or purge of a `--yes` run (that
  action's row then carries `uninspectable: [{pid, command}]`), the
  document's top-level `next` lists the commands: without `--sudo-scan`,
  `ckpt ws setup-holder-scan` when the helper is not usable yet (judged from
  the helper file alone; sudo is not run), then the same command line with
  `--sudo-scan` added (before a bare `--`; left out when an argument holds a
  control character); with `--sudo-scan`, which could not run the helper or
  got no answer for them, `ckpt ws setup-holder-scan` alone. The text ends
  with the same lines, after the actions. `next` is empty otherwise.
- any blocker of the `ws reclaim` plan (`ws/...`), whose `saves` and `frees`
  sizes the row also carries: among them, for a linked worktree, commits that
  only its detached HEAD (`ws/detached-commits`) or a ref of its own
  (`refs/worktree/*` and the like: `ws/worktree-ref-commits`) holds, which
  `--keep-branch` does not keep either. A stale reclaim never keeps a branch: a linked
  worktree with unpushed commits stays `ws/unpushed-commits` until they are
  pushed, and `--keep-branch` with `--stale` is refused (`cli/usage`).

`--yes` acts on the same report. Each candidate is rescued and verified,
moved into the trash area, looked at again (`ws/stale-changed` or
`ws/stale-in-use` move it back untouched), has what `.ckptignore` names
freed, and becomes `quarantined` until `reclaim.due_at` (`--grace`, default
`24h`). Each `due` workspace is purged: something using it, a tree that is
not the one quarantined, or any difference between its files' content and
the rescue holds it (`ws/stale-held`, state `held`, nothing deletes it); an
activity look that cannot be completed leaves it quarantined (`ws/cannot-tell`),
and so does an interrupted restore into the quarantined tree
(`ws/restore-interrupted-here`, or `ws/cannot-tell` for a record that cannot
be read; the run exits 3). A resumed quarantine also checks the record before
freeing ignored output. Anything that stops a purge later holds it. A
tree that matches is deleted as an ordinary reclaim finishes. The document
adds `actions`; each action's `result` is `quarantined`, `purged`, `held`,
`cannot_tell`, `refused`, or `unexpected` (the workspace ended in a state the
sweep did not expect; the run exits 3). Without `--dry-run` or `--yes` the report is printed and the
run refuses with `ws/reclaim-needs-yes`. `--purge-only` (with `--yes`) only
purges due quarantines and takes no new tree: what a timer runs. One acting
run (`--yes`, or `--move-back`) holds the store's stale-run lock at a time;
another refuses with `ws/stale-busy` and does nothing. Inside its loop, an
acting run takes each workspace's reclaim lock (below) for that workspace's
action only, and lets it go before the next. A workspace another reclaim
holds gets a refused row (`ws/busy`) and is left as it was, and so does one
whose record changed after it was judged (`ws/stale-changed`); neither
changes the exit code. `--move-back` holds the workspace's reclaim lock for
its whole run. A report without `--yes` takes no lock. A purge under way is
in phase `purging`; one that stopped is purged again by the next run, with
every check repeated, or moved back with `--move-back`. A purge never moves a
tree back by itself: anything that stops it holds the tree. One whose delete
had begun (its content had matched) is finished by the next run, `--purge-only`
included. A tree moved back, or sent back because it was in use, is no longer
released.

A linked git worktree's registration is locked for the quarantine, before
the move, with the reason `ckpt-quarantine <workspace> <op>`, so `git
worktree prune` keeps it while it waits; the purge removes the registration,
and moving the tree back removes that lock (only that one). One that a killed
`--move-back` left on a workspace that is ready again is taken over by that
workspace's next quarantine. A worktree the user locked is never quarantined (`ws/worktree-locked`). `ckpt ws list`
shows `QUARANTINED` (until when, and where) and `HELD` (and why), and
`--json` reports `health` as `quarantined` and `held`.

One reclaim of a workspace runs at a time. `ckpt ws reclaim <workspace>
--yes`, each workspace `--stale --yes` acts on (purge included) and
`--move-back` hold the advisory lock `workspaces/.reclaim-<id>.lock` from
before the plan until the run returns; a second one refuses with `ws/busy`,
exit 1, before it looks, and changes nothing. A look (`--dry-run`, or a run
without `--yes`) takes no lock (HAZARDS.md H170).

An ordinary `ckpt ws reclaim <workspace>` refuses a workspace whose `ws run`
session runs (`ws/session-active` in the plan, every system) or whose end
cannot be told (`ws/cannot-tell`, exit 3), as `ws restore` and `ws new
--recycle` do; only a session shown to have ended lets it on, and a session
begun after it looked stops it under the store lock before it writes anything
(`ws/session-active`). So the command of a `ws run` cannot reclaim its own
workspace: it must exit first. It also refuses a quarantined workspace
(`ws/quarantined`, with `due_at`) or a held one (`ws/stale-held`), and a run
that resumes a stale reclaim interrupted before its quarantine was recorded
finishes the quarantine instead of deleting. `ckpt ws reclaim <workspace>
--move-back` returns a quarantined or held tree to its path as a ready
workspace (`ws/not-quarantined` for any other state, `ws/move-back-failed`
when the path is taken). One that was stopped after the move is finished by
running it again, when the folder at the path is the recorded tree: its number
and its marker match, and no link leads to it. An interrupted restore rooted in the trash tree
blocks the move (`ws/restore-interrupted-here`), and an unreadable or
unresolvable record gives `ws/cannot-tell`. Build output freed in quarantine
does not come back.

On Windows `--stale` and `--move-back` do the same, with these differences
(HAZARDS.md W43 to W46):

- **Idle is shown, not read from the files.** Every time of a file can be set
  back on NTFS, so an old time proves nothing. NTFS gives each change the next
  number of the volume's change journal, and ckpt writes down how far the
  journal is at `ws new`, at `ws release`, at the end of a `ws run` that
  releases the workspace and at each `--stale --yes` (in
  `workspaces/change-journal.json`). A tree is idle when its newest change time
  is older than `--idle` and no entry has a higher number than one written down
  that long ago (`quiet_since` in its row). `stale/recent-change` also names an
  entry that says it is older than the journal shows. When there is nothing
  to compare with, the row is `stale/age-unproven` (cannot tell, exit 3): the
  first run on a store made by an older ckpt, a volume without a journal, a
  journal that was made anew, a clock that was set back. The message says when a
  run can tell. `--idle 0s` asks for no idle time and needs no proof.
- **Every program counts**, one that only reads or has only mapped a file
  included, whoever runs it: `stale/in-use` with `holders` as `ws reclaim
  <workspace>` lists them, or `ws/in-use` for those that would stop a delete,
  which its plan finds first. An entry that gives no answer is
  `stale/use-unknown` (cannot tell) and is in `unanswered`. `--sudo-scan` (and
  `CKPT_SUDO_SCAN`) does nothing, and the flag says so.
- **The same is asked again** right before the tree is moved and once it is in
  the trash area. If a program came in between, the tree is moved back
  (`ws/stale-in-use`); if it was changed in between, `ws/stale-changed`.
- **A workspace with named data streams is never taken** (`ws/named-streams`;
  the `Zone.Identifier` mark of a download does not count). No checkpoint holds
  them, and nobody reads a plan before a stale run. Take it by its name, where
  the plan counts them. A stream that is added later sends the tree back
  (`ws/streams-changed`), or holds it once it is in quarantine. One added after
  the very last look is deleted and counted (`named_streams_deleted` and
  `named_streams_deleted_at_least` in the action).
- **A purge that cannot be sure waits**: with an entry that gives no answer, a
  question to git that gets none, or a program whose owner is another account
  or not known, the tree stays in the trash area, whole, and the next run looks
  again. (If the purge had got as far as its last look, the workspace is
  `RECLAIMING` by then, and `ws list` says that a purge stopped part way.) A program of yours in it holds it, as on Linux. Where a refused action
  has a way out, `recover` and the line give it.
- **The 120 seconds** that a command waits for programs which do not let go are
  for all its workspaces together. Once they are used up it begins no other
  workspace, and the action says so (`ws/cannot-tell`).
- **A `ws run` session** is in session while its `ckpt ws run` runs
  (`stale/in-session`) and ended after that, in the same boot. One from an
  earlier boot of this machine, of another installation, of Linux, or whose
  runner cannot be asked about is `stale/session-unknown`, never ended (see
  `ws run` below).
- **`--move-back`** looks at the path first, and names the programs when
  Windows refuses the move (`ws/in-use`, nothing changed). If the Git
  lock could not be removed, `note` gives the command that does.

Exit 0, or 3 when any row or action is `cannot_tell`, a registry file is
damaged, or an interrupted restore blocks a quarantine or purge
(`ws/restore-interrupted-here`).

## Writing a checkpoint out as a new directory: `materialize`

```
ckpt materialize <ref> <new-dir> [--no-sync] [--threads <n>] [--store <dir>] [--json]
```

`materialize` writes the files of a checkpoint into a directory that does not
exist yet. It is the primitive a second working tree (an agent's workspace) is
made with, and it is as fast as `git worktree add` (`scripts/bench-materialize.sh`
measures both on any git repository). It never writes into, replaces or
deletes anything that exists, takes no store lock, moves no head and makes no
rescue: there is nothing to rescue.

- **The target.** `<new-dir>` must not exist (anything at it, an empty
  directory, a file or a dangling link included, refuses
  `materialize/target-exists`, exit 1, nothing written). Its parent must exist
  (`materialize/no-parent`: materialize creates no parents), is resolved to its
  real path (symlinks too, like any path you type), and must not be one other
  users can rename entries in (owned by another user, or writable by everyone
  without the sticky bit: `materialize/parent-unsafe`; a group-writable parent
  is accepted, as by `ws restore`, since a user-private group is the common
  case; Windows does not check the owner or permissions). A target inside the
  store refuses `materialize/target-in-store`.
- **How.** The tree is built in a private directory beside the target,
  `<parent>/.ckpt-materialize-<pid>-<random>/tree` (created mode 700; on
  Windows, which has no POSIX modes, it inherits the parent's permissions),
  every directory created once, every file created at its final name with
  `O_CREAT|O_EXCL|O_NOFOLLOW` and its mode (always set again on the open file,
  so neither the umask nor a default ACL changes it), every link with
  `symlinkat`, on up to `--threads` writers (default: the machine's cores, at
  most 8), each holding one directory open at a time (a tree with more
  directories than the open-file limit is fine). Every blob
  is hashed against its address as it is read (packed or loose): a damaged or
  missing object stops the run (`cas/corrupt-object`, `cas/missing-object`,
  exit 1) and nothing is placed. The finished tree is placed with one
  `renameat2(RENAME_NOREPLACE)` between the held parent and staging handles:
  anything that appeared at the target meanwhile wins
  (`materialize/target-appeared`, nothing at it touched), and a parent whose
  path no longer leads to the directory held since the start, or leads there
  through a link, refuses `materialize/parent-moved`. On every refusal the
  staging directory is removed; the message names it if it could not be.
- **What is written.** What `restore-files` into an empty directory would
  write: the checkpoint's files and links, judged by the same planner and the
  same name rules of the destination filesystem (Windows-unwritable names,
  8.3 aliases and case collisions refuse the whole run before anything is
  written, HAZARDS.md W23/W24). A path inside `.git`, the store or another
  protected boundary is not written, and the report says so (`not_written`).
  A checkpoint that holds a path below another of its entries (a file or link
  `a` and a file `a/x`) refuses `materialize/path-under-entry`, and an object
  whose size disagrees with the checkpoint's claim refuses
  `materialize/size-mismatch`, both before anything is placed.
  Manifests record no directories: an empty directory does not come back,
  and directories get the umask's mode.
- **Durability.** By default the staged tree is synced to disk with one
  barrier (`syncfs` on the staging tree's own handle on Linux; elsewhere each
  file and directory is synced) before the rename, and the parent after it,
  so a tree that was reported survives a power loss. `--no-sync` skips both:
  for a tree that can be made again from the store, which holds every byte of
  it (a power loss shortly after can lose or tear files in a tree that was
  reported). Nothing else changes with it. If the parent cannot be synced
  after the rename, the tree is in place but the run refuses
  `materialize/placed-not-durable` (`details.placed: true`). On Windows files
  and directories are flushed one by one; where the volume cannot flush a
  directory (NTFS can), `synced` is `false` even without `--no-sync`.
- **Crashes.** A run killed before the rename leaves only its
  `.ckpt-materialize-*` directory, which nothing reads; remove it. After the
  rename the whole tree is at the target (HAZARDS.md H144). `ws reclaim`
  treats such a name like its other private names.
- **Output.** Text: one line with the counts, size and time, and one about
  durability. `--json`: `schema` (1), `checkpoint` (full id), `target`,
  `files`, `links`, `directories`, `bytes`, `durable`, `synced`,
  `not_written` (`[{path, boundary}]`), `staging_left` (a path or `null`) and
  `elapsed_ms`.
- **`restore-files` is unchanged.** It still makes an existing directory match
  a checkpoint, with its rescue, intent record and root identity; into an
  empty `--root` it is several times slower than `materialize` and is not
  routed to it, because it changes a directory that exists (and keeps its
  identity) rather than creating one. `prove` keeps rehearsing the real
  restore executor; `ws restore` builds its staged tree with this writer.

## A new workspace: `ws new`

```
ckpt ws new <name> [--rev <git-rev>] [--branch <new-branch> | --detach]
                   [--path <dir>] [--sync | --no-sync] [--threads <n>] [--dry-run]
                   [--sudo-scan] [--store <dir>] [--json]
ckpt ws new <name> --fresh [...]
ckpt ws new <name> --recycle [--dry-run] [--sudo-scan] [--no-fallback] [--no-sync] [...]
ckpt ws new <name> --recycle-from <workspace|slot> [--dry-run] [--sudo-scan] [...]
ckpt ws new <name> --continue | --abandon
ckpt ws path <name|id> [--json]
```

`ws new` makes a new linked git worktree of the project's repository and
registers it as a workspace, in one step. Without a route flag it first
looks for a released workspace of the project whose tree it could take over
in place, build output and all, and recycles it when that is expected to be
sooner than a fresh tree and a cold build ([when ckpt
chooses](#when-ckpt-chooses-the-route)); otherwise it makes a fresh tree, as
`--fresh` always does. The output says which (`route`). `scripts/bench-ws-new.sh`
measures it against `git worktree add` on any repository. Run it in a
project whose store is `<project>/.checkpoints` and whose directory is a git
work tree (the main checkout or a linked worktree); elsewhere it refuses
`ws/new-no-project`. Like `materialize` it creates and never writes into,
replaces or deletes anything that exists, so it takes no `--yes`.

- **The commit.** `--rev` (default `HEAD` of the project) is resolved in
  process by the git reader (a full id, `HEAD`, a ref name, or a short name in
  git's order: `refs/<n>`, tags, branches, remotes; annotated tags peeled);
  any other syntax (`HEAD~2`, an abbreviated id), a pseudo-ref (`ORIG_HEAD`,
  `FETCH_HEAD`, ...), a name that is also a file in the git directory, and any
  name the reader does not find are asked of `git rev-parse`. A revision that
  names no commit refuses `ws/new-no-such-rev`.
- **The branch.** A new branch, `--branch` or else the workspace's name (what
  `git worktree add <path>` does), is created at the commit; `--detach` makes
  none. Everything `git worktree add -b` would refuse is refused first,
  before anything is written: a name `git check-ref-format --branch` does
  not accept exactly as written (`ws/new-bad-branch`: `HEAD`, `@{-1}`,
  `-x`), a branch that exists or is checked out (unborn) in a worktree
  (`ws/new-branch-exists`), and a ref above or below it, loose or packed
  (`ws/new-branch-conflict`: a branch agent next to agent/x). The branch is made
  privately, before anything is public, with `git update-ref
  refs/heads/<b> <commit> ""` (create-only): a branch someone made
  meanwhile is never taken (`ws/new-branch-exists`, the run kept for
  `--abandon`).
- **Where.** `--path`, else the lowest free neutral slot `<project
  parent>/<project name>.ws/slot-NN` (`slot-01`, `slot-02`, ...: free when
  nothing is at it and no live record names it): a sibling of the project,
  so the project's own `git status` and saves never see its workspaces. The
  workspace's name lives only in the registry; `ckpt ws path <name>` prints
  its folder (`--json`: `{schema, name, workspace_id, path, state}`). A
  later workspace can take a released folder over, build output and all
  (recycling, below), because build tools tie their output to the
  absolute path. A workspace adopted or made with `--path` keeps its path.
  Two `ws new` started together that pick the same slot do not both get it:
  the one that finds it claimed takes the next free one.
  The `.ws` directory is made when missing; nothing else is. The target must not exist (`ws/new-target-exists`), nor be a path git
  still has a worktree registered at (a locked registration whose tree was
  deleted by hand, say: `ws/new-target-registered`, which names it and its
  lock's reason, prints no command, and leaves dropping it to you; the
  default slot skips such
  paths, relative `gitdir`s included), its parent must
  exist and be a directory other users cannot rename entries in
  (`ws/new-no-parent`, `ws/new-parent-unsafe`, the `materialize` rule), and
  it may not be inside the store (`ws/new-target-in-store`) nor inside a
  workspace being reclaimed (`ws/new-path-claimed`). The name follows
  `ws adopt`'s rules and must be free (`ws/name-taken`).
- **On macOS.** Only a fresh, unsynced checkout runs, and git always does
  it (`--sync`, `--recycle`, `--continue` and `--abandon` refuse
  `cli/unsupported-on-macos`; any other mode the plan would take refuses
  `ws/new-mode-unavailable`). The destination's parent, the store and the
  Git common directory must each be on APFS, checked separately before
  anything is recorded, previews included (`ws/unsupported-filesystem`). The
  destination may not be inside the project, the store or the Git common
  directory (`ws/new-target-nested`). Every path in the commit, implied
  directories included, is compared under the destination volume's case and
  Unicode rules and the new branch name under the Git volume's: an alias, or
  a name that aliases `.git`, the marker or ckpt's temporary gitfile at the
  root, refuses `ws/apfs-name-conflict`. A Git branch checked out but not yet
  made in another worktree counts. A Git administration path with a
  component that is not a directory, or that is a link or a mount point,
  refuses `ws/new-admin-unsafe`. The target is compared with every live
  workspace and Git worktree with links resolved (`/tmp` is `/private/tmp`)
  and under the destination's case and Unicode rules, nesting included
  (`ws/new-path-claimed`, `ws/new-target-registered`). The `.ws` directory,
  and `ckpt-staging`, `worktrees` and `info` in the Git directory, are made
  with mode 0755 (a stricter umask still applies); one another run made
  meanwhile must pass the parent rule (`ws/new-parent-unsafe`). The
  checkout is staged privately and published with an exclusive rename.
  Every directory the run holds (the parent, its staging, the staged tree,
  the private registration) is checked at its name without following a link
  or crossing a mount before each step that uses the name, and right before
  each rename: anything moved, replaced or mounted over refuses
  `ws/new-staging-changed`. A target taken after the checkout refuses
  `ws/new-placing-blocked`. A run that stops keeps its artifacts and its name
  reserved: use another name.
- **Repositories it does not register.** A repository whose refs are kept
  in another backend than files (`extensions.refStorage`, reftable:
  `ws/new-ref-storage`); one whose configuration has any `includeIf
  "gitdir:..."` or `"gitdir/i:..."`, matched now or not, anywhere in its
  include closure (every include followed whatever its condition, so one
  behind an `onbranch:` include the new branch would turn on counts too:
  `ws/new-conditional-config`, since it can apply differently to the
  registration ckpt prepares and to the one it publishes); and sparse
  checkout, a partial clone, a promisor remote or a partial clone filter,
  in effect now or set anywhere in that closure
  (`ws/new-unsupported-repository`), are refused before anything is
  written. Booleans are read as git reads them
  (`yes`, `1`, `on`). A git that does not answer refuses
  `ws/new-git-unanswered`.
- **How (the fast path).** The commit's tree is a checkpoint in the store:
  the first workspace of a tree imports it (every blob read in process,
  verified against its git id, written into the store once; the checkpoint is
  kept on the head `git-imports`, which `ckpt delete git-imports` frees), and
  `cache/git-tree-<tree id>.json` remembers it, so the next workspace of the
  same tree (any commit with that tree) imports nothing. The tree is written by
  `materialize`'s writer into `<parent>/.ckpt-wsnew-<ws>-<op>/tree` (mode
  700) with git's file modes under your umask, the empty directory git makes
  for each submodule (gitlink), and the workspace marker; registered and placed as
  below, with an index `ws new` writes itself from the blob ids and the
  stat of every file it just wrote (taken on the file's own descriptor once
  it is written). `git status` right after is clean and
  reads no file. No filter or hook of the repository runs. Files are written
  on `--threads` writers; without it, the default (the machine's cores, at
  most 8) grows by one writer per 64 MiB of the tree's content, up to 32 and
  the number of cores, since every byte is hashed before it is written. Every file carries
  the last instant of the second before the write began as its modification
  time (so git's racy-clean rule never makes the first `git status` re-read
  the tree; HAZARDS.md H147).
- **The slow path.** When `git checkout` could write anything other than the
  committed bytes, git does the checkout (its filters run; hooks do not):
  `GIT_DIR=<P> GIT_WORK_TREE=<S>/tree git read-tree -u --reset <commit>`
  through the run's private registration P, into its private staging S,
  and the tree is registered and placed as below. The attributes are asked of git:
  `git check-attr --cached` of `filter`, `ident`, `working-tree-encoding`,
  `eol`, `text` and `crlf` for every path, through a private index of the
  commit's tree, so every attributes source git reads counts, on any git
  version. Any filter, ident or encoding, any `eol` but `lf`, and `text`
  rules under `core.eol=crlf` take the slow path; so does `core.autocrlf=true`
  when any path's attributes leave its line endings undecided (`-text`, `binary`,
  `crlf=input` and `eol=lf` decide them, as Git itself says for each path; `text=unset`
  decides nothing), and so do
  `core.symlinks=false`, sparse checkout, `submodule.recurse`, `attr.tree`,
  a conditional include that could apply to the new worktree and not to the
  project (`includeIf "onbranch:..."`; a `gitdir:` one is refused, above),
  a repository the
  reader cannot read (a SHA-256 one, say), and a tree it cannot import.
  `text`, `text=auto`, `eol=lf`, `binary` and every attribute git does not use
  for conversion keep the fast path. A repository that borrows objects
  through `objects/info/alternates` (`git clone --shared` or `--reference`)
  keeps it too: the reader follows each absolute path there, and the stores
  those name, as deep as git does (a relative or quoted entry, one holding a
  carriage return, or `http-alternates`, is a repository the reader cannot
  read). Its objects are verified like any other. The imported checkpoint
  holds its own copy of the tree's file contents, but the workspace's git
  still borrows from the same stores, and the next `ws new` reads the commit,
  its trees and its links from them again. The output (`method`,
  `fallback_reason`) says which ran and why. On the fast path every blob is
  hashed as a git blob with collision-detecting SHA-1 before it is written
  and compared with the id the commit names for its path. A copy that fails
  this check is hashed against its SHA-256 store address. A copy that fails
  both is skipped and the next stored copy is tried; when none is left, the
  run refuses `cas/corrupt-object`. A copy that matches its store address but
  not the commit refuses `ws/new-content-mismatch`, and the cached tree
  mapping is forgotten (the next run imports afresh). Either refusal comes
  before anything is placed.
- **Registered, then placed.** ckpt never runs `git worktree add` or `git
  worktree repair`. Everything is built privately first: the registration
  in P, `<common>/ckpt-staging/.ckpt-wsnew-<ws>-<op>/` (`commondir`, `gitdir` naming
  `<target>/.git`, HEAD, the index, the project's `config.worktree`
  without `core.bare`/`core.worktree`, and `locked`, whose reason is the
  run's nonce, `ckpt <nonce>`), and the tree in S,
  `<parent>/.ckpt-wsnew-<ws>-<op>/tree` (mode 700), with its `.git` file
  and ckpt's marker (excluded from git, in `<common>/info/exclude`, before
  it is written). Then, each step recorded before it is taken: the branch;
  a fingerprint of P (each file's name and digest) and the worktree id; P
  renamed, replacing nothing, to `<common>/worktrees/<id>` (the next free
  id when that is taken); a `placing` sentinel written durably into S; S's
  tree renamed, replacing nothing, to the target (the parent synced in
  every mode); the sentinel and S removed; the record `ready`; and last
  ckpt's lock removed, by its exact text. Nothing is at the target before
  the tree is whole and its registration complete; `git worktree list`
  shows it, locked by ckpt, from the publication until the record is
  ready.
- **The record.** A `creating` record (registry schema 2) naming the target,
  S, and P with the planned worktree id is durable before any of them
  exists; it becomes `ready` (backend `created`, `base.vcs_rev`
  the commit, `base.checkpoint` the import) once the tree is placed and registered, with its
  `create` object kept (`phase: done`). Every `ws` verb then works on it.
  `ws reclaim` and `ws adopt` of its path refuse a `creating` workspace
  (`ws/creating`); `ws save`, `ws run` and `ws release` refuse it as not
  ready.
- **Durability.** Creating is lighter than deleting: a new tree holds
  nothing git does not, so by default its files are not synced (git syncs
  none in a checkout either). The one way to sync them all at once is a
  filesystem-wide barrier (`syncfs`), which also waits for every other
  program's unwritten data on the same disk: seconds on a busy shared disk,
  once over ten minutes. `--sync` runs that barrier over the staged tree
  before anything is published from it (both paths; `ws/new-not-durable`
  when it fails). Without it, on Linux the fast path syncs one small file it
  has just written every 100 ms while the tree is written: the filesystem's
  journal then commits the new entries as they are made, and the syncs that
  follow the tree do not wait for all of them at once. Nothing is promised of
  those files or of the tree by it. The record, the private registration, the `.git` file, the
  marker, the `placing` sentinel and the parent directory after the rename
  are made durable in every mode. The record keeps whether the tree was
  synced (`create.tree_synced`) and the boot it was written in
  (`create.boot_id`, Linux's `boot_id`): a run resumed in another boot, whose
  tree was never synced and never public, builds the tree again instead of
  taking up one a power loss may have torn (HAZARDS.md H168). A ready
  workspace whose tree was never synced is flagged by `ws list` and
  `ws status` once the machine has restarted (or always, where a restart
  cannot be told) until `ckpt ws verify` checks it (below). A resume keeps
  the mode its run recorded: without `--sync` it goes on with it, and with
  `--sync` a run that began without refuses. `--no-sync` is
  accepted and changes nothing for a new tree; with `--recycle` it keeps its
  meaning (below).
- **Interrupted.** A plain rerun of the same name refuses
  `ws/new-interrupted`. One `--continue` or `--abandon` runs at a time (a
  second, or one while the first run still works, refuses `ws/new-busy`).
  (What Windows does otherwise is
  [above](#ws-new---continue---abandon-and---sync-on-windows).)
  Both decide from the record and what is there, in one place, and never
  take a git that does not answer for an answer. `--continue` stops on any
  question git did not answer, before it changes anything
  (`ws/new-git-unanswered`, everything kept); `--abandon` needs fewer
  answers, since one missing only makes it keep more (a registration it
  cannot read stays registered), and it stops when it cannot tell which
  locks are the run's. Until the sentinel is written the tree was never
  public: P and S are the run's own, but for what somebody put or changed in them
  ([what is kept](#what-a-stopped-ws-new-keeps-linux-and-windows)). `--continue`
  builds again what is missing and goes on, `--abandon` removes them, and a registration the run published
  is taken back only while it is still byte for byte what the run
  recorded and the target is absent (otherwise only ckpt's lock is
  removed from it and it is described). A branch the run made is kept and
  taken up, and named by `--abandon`; a git lock left on it by a
  `update-ref` that stopped part way (`refs/heads/<b>.lock`) stops the run
  (`ws/new-branch-locked`: whose it is cannot be known, so ckpt leaves it
  and says so; HAZARDS.md H166), and so does another worktree that has the
  branch checked out (`ws/new-branch-in-use`), or when an existing branch
  has moved since the run began (`ws/new-branch-moved`). Once the sentinel exists,
  or the record says `placing` or later, the tree may have been public:
  from then on nothing of it is deleted or rewritten. `--continue` renames
  a tree still in S to the target when that is free (when it is taken,
  `ws/new-placing-blocked`, both kept), and finishes a tree at the target
  only when it carries the run's marker, its `.git` and the registration
  name each other exactly, HEAD, the branch and the commit are the
  planned ones, the branch is checked out nowhere else and git can read
  the commit. A tree still in S is checked the same way before it is
  placed, without rewriting anything, and once it is placed every check is
  made again before the record says ready. Anything else (a commit or a branch switch since, the
  owner's own `git init`, a marker gone after `git clean -fdx`, a tree
  moved, deleted or replaced by a symlink, the registration gone) refuses
  `ws/new-not-ours` and names only `--abandon`. `--abandon` then places a
  tree still in S at a free target, removes ckpt's lock from every
  registration that carries it (by admin directory) and ckpt's own marker
  (only while it is still the one this run wrote), deletes nothing else,
  says in words what is left (the registration, the path it names, the
  branch: yours to keep or drop) and drops the record. No shell command
  about git is printed, except `git branch -d` for the branch the run made,
  which Git refuses while a worktree has it or it has commits of its own, and
  `rm -- <admin>/locked` for the run's own
  lock when ckpt could not remove it, and then the record is kept (a lock
  never outlives the record that names it). A workspace whose record is `ready` but whose lock a crash left
  on is never stuck: `ws list` says so (and changes nothing), reclaim does
  not take it for the owner's lock, and the next `ckpt ws run`, `ws
  release`, `ws reclaim` or `ws new --recycle` of it removes it before it
  acts. A failure of the fast path's store write removes its staging and
  its record (nothing else was made); any later failure keeps the record
  and says what failed, for `--continue` or `--abandon`. The
  only things `ws new` ever deletes are its own P and S before anything was
  public (a container holding the sentinel refuses `ws/new-staging-refused`)
  and its own marker in a tree it lets go of. A staging directory no record
  names (a crash in the moment before the record was durable) is named by
  the next `ws new` there, and so is one that `--abandon` kept. No command that
  deletes its files is printed: what ckpt can prove to be its own it removes itself,
  so whether the rest goes is yours to decide (HAZARDS.md H148, H197).
- **Output.** Text: the path, the branch and commit, how the files came
  (store or git, imported or not, synced), the time of each step, and notes.
  `synced` is true for a checkout by git with `--sync` too.
  `--json`: `schema` (1), `dry_run`, `workspace` (the record without its
  nonce), `method` (`fast` or `git`), `fallback_reason`, `commit`, `branch`,
  `checkpoint`, `imported`, `files`, `links`, `bytes`, `synced`, `resumed`,
  `index_prepared`, `git` (`{kind, detail, commands}`), `elapsed_ms` (an
  object of steps, `total` included) and `notes`. `--dry-run` prints the
  plan for fresh creation (`target`, `rev`, `commit`, `branch`, `method`,
  `cached_checkpoint`) or recycling. Git 2.40 and newer inspect checkout
  attributes directly in the selected tree. Older Git uses a private index
  in the system temp directory. A recycle preview also uses private system
  temp space for Git's ignore checks. The project, workspace, Git directory
  and store are left as they were. Interrupted-run recovery refuses `--dry-run`.

## Possibly torn workspaces: `ws verify`

```
ckpt ws verify <name|id|path> [--store <dir>] [--json]
```

`ws new` does not sync a new tree by default. A power loss in the seconds
after it can leave a file of the tree empty or torn while its name, and the
stat data git's index holds, survive; git then calls the file unmodified,
because its check compares stat data, not bytes (HAZARDS.md H168 (c)).

- **The flag.** `ws list` and `ws status` mark a ready workspace
  `torn_risk: "restarted"` (`POSSIBLY TORN` in text) when `ws new` wrote its
  tree without a sync, nothing verified it since, and the machine has
  restarted since (Linux `boot_id`), or `"restart_unknown"` where a restart
  cannot be told (no boot id: macOS, a record without one). On Windows the moment
  the system started stands in for a boot id, so a clock that was set counts as a
  restart. Otherwise
  `torn_risk` is `null`. A workspace that `ws restore` brought back is not
  marked: the whole tree was written anew and flushed before it was placed. It
  never changes a verdict or an exit code.
- **The check.** `ws verify` lists the tracked regular files with
  `git ls-files -s -v`. It leaves out the ones git was told not to watch
  (skip-worktree, assume-unchanged: `unwatched`; a local edit there is
  expected) and the ones `git diff-files` already sees as changed
  (`modified`, left to `git status`), and hashes every other one as git would
  store it now. Each file is opened once, never through a link in its last
  place, and the bytes hashed are read through that handle. They are hashed
  in-process only when git's clean conversions cannot change them (SHA-1
  repository, or the raw bytes through `git hash-object --no-filters` in
  another; no `filter`, `ident` or `working-tree-encoding` attribute; no CR
  for a line-ending rule to remove, or git's resolved action is binary,
  `auto` or none, under which its own staging keeps the CRs a blob already
  holds (with a `filter` set as well, such a file goes to `hash-object`,
  which normalizes it and reports a false difference); where `check-attr` prints `text` or `crlf` as `set` or `unset`,
  which a value spelled so also prints, the action is asked of
  `git ls-files --eol`); otherwise the same bytes go through
  `git hash-object --stdin --path`, so the repository's current filters and
  line-ending rules apply. The
  handle's identity is read before and after the bytes and must not move,
  and it is what the sync and the last look are bound to.
- **Differs** (`action: "differs"`, exit 1): a file whose hash is not its
  blob and that git still does not see as changed, with the index listing
  as it was read (a moved index is `changed`). A power loss soon after
  `ws new` leaves exactly this, but so does a write git's stat check missed
  (same size, mtime put back, with `core.trustctime` off) or a filter or
  line-ending rule changed since the checkout, so nothing is changed and
  nothing is recorded. The advice keeps the current bytes: on Unix,
  `mkdir -- '<tree>/<file>.ckpt-differs-<time>' && mv -- '<tree>/<file>'
  '<tree>/<file>.ckpt-differs-<time>/<name>' && git -C '<tree>'
  checkout-index -u -- '<file>'` (`mkdir` refuses a name that is taken, by a
  file or a directory, so nothing more runs then; the rename moves whatever
  is at the name at that moment, so nothing is unlinked unseen; the file is
  moved away because git skips a file whose stat matches its index;
  `checkout-index` takes the name literally and writes git's bytes only
  where nothing is, so a file an editor puts back meanwhile is not
  overwritten); on Windows the same in words.
- **Changed** (`action: "changed"`, exit 3): files, directories or git's
  index changed while they were being checked: a mismatch git sees by the
  time of a second look; a file whose identity moved while it was read, or
  whose handle, when it is synced or at the last look, is not the file
  hashed (its device, inode, size, mtime or ctime on Unix; its volume,
  128-bit file id, size and last-write time on Windows); a link put in a
  file's place; a directory holding one whose handle or path is not the one
  it was (a link or a fifo put in its place is never followed or waited
  on); any
  change to `git ls-files -s -v` (a blob staged, a file made watched or
  unwatched). Nothing is recorded; a run on a quiet tree decides.
- **What `verified` promises.** Every file git watched and called unmodified
  was read through one handle, the bytes read hashed to its index blob
  under git's clean conversions (the attributes, resolved end-of-line
  actions and `filter.*`/`core.*` settings deciding them are read before the
  files and again at the last look, and must not change; what a filter program itself does is not
  looked at),
  and that same file was flushed after it was read. The flag is about the bytes `ws new` wrote: a
  write by anyone after a file was read is a later write, like an edit after
  the run, and its durability and whether git sees it are that writer's
  (git has the same exposure for every edit). The last look catches most
  such writes and records nothing then, but it is not part of the promise:
  a write after it, two same-size writes in one timestamp tick of a
  filesystem with coarse times, or on Windows a same-size write that puts
  the last-write time back, is not seen.
- **Verified** (`action: "verified"`, exit 0). When every file checked holds
  git's bytes, each one's bytes are made durable (`fdatasync`, eight at a
  time, writeback started first; a write handle's `FlushFileBuffers` on
  Windows) and, on Unix, every directory holding one is fsynced (`ws verify`
  does not flush directories on Windows yet); never a filesystem-wide sync. Then the files and the
  index are compared with what was hashed once more, and only then does the
  record keep `create.tree_verified_at`: the flag is gone for good. A file
  that cannot be made durable refuses `ws/verify-not-durable` and records
  nothing.
- **Nothing to do** (`action: "nothing_to_do"`, exit 0) for a tree synced when
  it was made (`--sync`), verified before, or not made by `ws new`.
- Refusals (exit 1, nothing recorded): `ws/not-ready`, `ws/verify-not-here`
  (the tree or its marker is not there), `ws/verify-unreadable` (a tracked
  file cannot be looked at), `ws/verify-unsupported-name` (a tracked name that
  is not UTF-8), `ws/verify-git-failed` (a file git cannot read included),
  `ws/verify-ambiguous-filter` (a filter driver named `set`, `unset` or
  `unspecified`, which `git check-attr` cannot tell from those states),
  `ws/verify-changed` (the record changed meanwhile). No eligible file (a
  tracked, merged, regular file git watches and calls unmodified) is ever
  skipped while the tree is called verified.
- On macOS the workspace and the store must be on APFS
  (`ws/unsupported-filesystem`). Tracked paths that alias one another under
  the volume's case and Unicode rules refuse `ws/apfs-name-conflict`, even
  when git calls them modified. Files are flushed with `F_FULLFSYNC` through
  held directories, and a workspace or index that moves or changes while it
  is checked records nothing and keeps the warning. git runs with the
  workspace volume's `core.ignoreCase`, as `ws new` checked the tree out.

`--json`: `{ "schema": 1, "action", "workspace": <record>, "checked",
"modified", "unwatched", "synced", "differs": [ "<path>" ] }`.

## Recycling a released workspace: `ws new --recycle`

`ckpt ws new <name> --recycle` turns a released workspace's tree into the new
workspace IN PLACE, so its build output (`target/`, `node_modules/`, whatever
`.ckptignore` names) is warm for the next agent. A plain `ckpt ws new <name>`
does the same when the estimate below says it pays off. The protocol, its phases and
crash seams are in `checkpoint_workspace::recycle`; the hazards are H150-H154
and H205 in [HAZARDS.md](HAZARDS.md#recycling-a-released-workspace-ws-new---recycle).
Two flags rather than an optional value, because no flag takes an optional
value (a bare `--recycle <x>` would read `<x>` as a second name):
`--recycle` picks, `--recycle-from <workspace|slot>` names one (by name, id,
path, or a slot folder of `<project>.ws`).

- **Which tree.** A `ready` workspace of this project whose owner released it
  (`ws release`; one that merely looks idle never is: `ws/recycle-not-released`),
  with no running `ws run` session (`ws/session-active`), its tree and marker
  in place (`ws/marker-mismatch`, `ws/tree-missing`, ...), a linked worktree
  of the project's repository (`ws/recycle-not-linked`; never the project's
  own tree, `ws/recycle-project-tree`) that nobody has locked (`git worktree
  lock`: `ws/worktree-locked`, also when the lock comes after the plan), that no process of yours uses (the
  holder scan of `ws reclaim --stale`: `ws/recycle-in-use`; a process it
  cannot inspect makes it `ws/cannot-tell`, exit 3, unless `--sudo-scan`
  reads those through `sudo -n`; one that began less than ten seconds before
  ckpt may be over soon, so ckpt looks again for up to two seconds), with nothing `ws reclaim` would refuse
  (unreadable paths, nested repositories, mounts, an operation in progress,
  commits only a detached HEAD holds, `ws/...`), no staged changes (the
  index is replaced: `ws/recycle-staged`), nothing in the worktree's Git
  directory that a new worktree does not have and that is not known to be safe
  to drop (a submodule's `modules/`, a `sequencer/`, another tool's folder:
  `ws/recycle-git-entry`, which names it; a lock file: `ws/recycle-git-locked`),
  no ref of the worktree's own (`refs/worktree/*`, `refs/bisect/*`,
  `refs/rewritten/*`) that alone names something (`ws/worktree-ref-commits`:
  make a branch for it), and no path of the new commit
  inside or above a carried-forward root (`ws/recycle-path-conflict`). Any
  other state refuses `ws/recycle-not-ready`. A commit the fast path of `ws
  new` would not write, by the project's configuration, is never recycled into
  (`ws/recycle-git-path`); the previous agent's own (`config.worktree`, a
  sparse checkout) does not count, as the tree does not keep it.
  `--recycle` takes the eligible tree whose commit differs from the new one
  in the fewest paths (the warmest), and passes over the others with their
  reason (the document's `considered`). When none qualifies, a fresh `ws
  new` is made and the output says why (`recycle: {fallback,
  warm_build_lost, reason, next, considered}`); `--no-fallback`, or
  `--recycle-from`, refuses instead (`ws/recycle-none`, with `considered` and
  `next` in its details, or that workspace's own refusal). `warm_build_lost`
  is `true` when released trees were there and none was taken: the new
  workspace starts without their build output, and the text line says so
  (`NOT recycled: ... the warm build ... is lost`). A tree refused only
  because some of your processes could not be inspected carries them in its
  `considered` row (`uninspectable: [{pid, command}]`), the reason names
  them, and `next` lists what to run: `ckpt ws setup-holder-scan` when the
  helper is not usable yet (judged from the helper file; sudo is not run),
  then the recycle with `--sudo-scan` (this command line itself for a
  `--dry-run` or a refusal, which made nothing, with the flag before a bare
  `--` and left out when an argument holds a control character; `ckpt ws new
  <next-name> --recycle --sudo-scan` once the fresh workspace has taken the
  name). With `--sudo-scan` on, the reason says why it did not settle them
  (the helper could not be run, or did not answer for them) and `next` is
  `ckpt ws setup-holder-scan` alone. `next` is empty when no tree was refused
  for uninspectable processes. The `ws/cannot-tell` such processes cause
  for `--recycle-from` or `--continue` carries the same `uninspectable` and
  `next` in its details (`next` only when it is not empty). `--path` is
  refused: a recycled tree stays where it is.
- **What happens.** (1) Everything in the tree `.ckptignore` does not name is
  saved onto the old workspace's head and proven, as a reclaim's rescue is:
  every object read back and re-hashed, the tree walked again and compared.
  (2) Both records are written in one store lock: the old one `recycling`
  (with the rescue, the commit, the branch, the staging directory), the new
  one `creating`. (3) The files the new commit has and the tree does not (or
  holds otherwise: content, permission bits, link target) are written into a
  private container beside the tree, `.ckpt-recycle-<ws>-<op>/files` (mode
  700), by `ws new`'s writer, each blob checked against its git id. (4) Every
  file to remove (not in the new commit, or different there) is removed only
  through the reclaim's last look: moved aside, its content re-hashed on the
  open handle and compared with the rescue, then unlinked. Untracked and
  git-ignored files (`.env`, local settings, `.claude/`, notes) all go this
  way. Every file that stays must still carry the stat it was proven with;
  a file the rescue does not hold, or one that changed, stops the run and is
  kept (`ws/recycle-changed-after-proof`). What `.ckptignore` names and
  `.git` are never entered. Emptied directories the new commit does not have
  are removed (`rmdir`). (5) Each staged file is renamed into the tree
  without replacing anything (`ws/recycle-path-taken` when something took its
  name). (6) The tree is walked once more and must hold exactly the new
  commit's entries (outside what `.ckptignore` names); the index is written
  from those stats, the new branch made at the commit (`git update-ref`,
  never moving a ref: `ws/recycle-branch-taken`), HEAD pointed at it. No
  hook or filter runs. (7) The marker becomes the new workspace's, the old
  record `recycled` (its rescue stamped, as a reclaimed one's), the new one
  `ready` (`recycled_from` names the old). Every directory a removal or a
  rename touched is synced before the next phase is recorded, in every mode;
  the staged files are never synced: they are copies the store holds, each
  checked (bits, bytes, link target) right before it is placed and written
  again from the store when it is missing, torn or wrong. Each file's
  bytes are made durable (`fdatasync`, never a filesystem-wide sync) before
  its name is in the tree; `--no-sync` skips that. A placed file whose bytes
  or bits are not the commit's stops the run in either mode
  (`ws/recycle-changed-after-proof`), kept where it is and named; after a
  `--no-sync` run the message adds that it may be a tear or an edit, which
  nothing tells apart and no rescue holds: copy it out, then delete it and
  `--continue` writes it again. A resume keeps the durability the
  recycle was started with, whatever its own flags (a note says so). A path
  not yet placed that someone wrote meanwhile is never moved or overwritten
  (the rename is no-replace: `ws/recycle-path-taken`). A staging directory
  left behind is named with `rm -rf` only when all in it was checked
  to be ckpt's copy of the commit's file at its path (so the store holds it);
  otherwise the note says to look first. What ckpt did not put there, an edit of
  a staged file included, is named and never used, written over or removed.
  Before the files are placed, `--continue` would have to stage them again, so
  it refuses (`ws/recycle-staging-changed`, or `ws/recycle-staging` for a
  directory that others can write in), with what to do. Later it finishes, and
  the directory stays with what is yours in it. The new branch
  and HEAD are written durably too (the ref's directories are synced after it). A carried root that is a
  link or a file, not a directory, is not recycled
  (`ws/recycle-root-not-directory`); every check that could refuse later is
  made before the first removal. A commit the repository no
  longer has when `--continue` runs refuses `ws/recycle-commit-gone`.
- **What stays.** The tree keeps its path, its git worktree registration and
  every file whose content and mode the new commit has unchanged (same inode,
  same mtime: what keeps a build warm); rewritten files get the time they are
  written, or a later one: none is older than a build that ended before they
  were placed. The previous agent's branch is never touched. Tool state other
  programs keep by the folder's path (Claude Code's
  `~/.claude/projects/<path>`, editors' workspace storage, direnv) is outside
  the workspace and the store: it is listed (`tool_state`), never cleared.
- **What Git keeps for the one worktree starts anew.** `config.worktree` (what
  `git config --worktree` wrote: an identity, `core.hooksPath`) becomes what a
  fresh `ws new` gives. What the previous agent set there is in no rescue: a
  note in the plan and the report (`notes` in `--json`) names the settings
  that go, not their values. The worktree's own refs go, named in a note; a
  branch, tag or remote holds what they named, or the tree was refused. So do
  sparse-checkout patterns, `ORIG_HEAD`, `FETCH_HEAD` and texts that Git's
  commands left for an editor. The reflogs of HEAD and of `ORIG_HEAD` and its
  like stay: they can be the last name of a commit.
- **Generated build configuration.** An ignored local `.cargo/config.toml`
  is rescued and cleared like other local settings. Keeping the slot path
  preserves path-keyed build output, but does not preserve the configuration
  that selects it. After recycling, run your trusted workspace setup command
  to regenerate local configuration before building. That command should
  refuse to overwrite customized or tracked configuration: the target
  commit's tracked files must stay exact. Do not add all of `.cargo/` to
  `.ckptignore` to keep configuration across owners; it may contain identity,
  credentials or settings that belong to the previous workspace.
  `scripts/bench-ws-recycle.sh` accepts `BENCH_SETUP` for this step and includes
  its elapsed time in the sum of workspace, setup and build timings. `BENCH_BIN` selects
  a prebuilt executable, `BENCH_ORDER` controls arm order, and `BENCH_RECEIPT`
  writes timing rows to a new JSONL file. In fleet mode each arm receives a
  separate compiler cache seeded from the same previous build. Fleet mode
  requires sccache with private Unix socket support and ignores inherited
  `SCCACHE_*` settings. `BENCH_LOG_DIR` names a new directory for retained logs;
  when omitted, logs go beside the receipt or into a separate temporary folder.
  Setup receives the same `CARGO_TARGET_DIR` as the corresponding build.
- **The way back.** `ckpt ws restore <old id> --to <dir> --yes` brings the
  previous agent's files back elsewhere, on its own branch when that is
  still at the commit it was on (the old record's path is the new
  workspace's, so `--to` is needed).
- **Interrupted.** A plain rerun refuses `ws/new-interrupted`. `ckpt ws new
  <name> --continue` finishes from the recorded phase: before the removals
  it proves the tree again and stages again; during them, anything added or
  changed since the proof is first saved as one more rescue checkpoint (`ws
  restore` combines them), then the removals go on; once files are being
  placed only the renames, git and the records are left. `--abandon` before
  anything was removed (every rescued path still in the tree with its bytes;
  files added since are just extra and are named in the note) puts the old
  workspace back exactly (`ready`, still
  released; the staging is removed); after, nothing more is removed or put
  back: the old record becomes `recycled` with its rescue, the new record is
  dropped, ckpt's marker is removed, and the tree is left standing (git still
  has it registered; the message says how to drop it). `ckpt ws list` shows
  `RECYCLING` and `RECYCLED`. `ws reclaim`, `ws save`, `ws release`, `ws run`,
  `ws adopt` and another recycle refuse a recycling workspace (`ws/recycling`,
  `ws/not-ready`, `ws/recycle-not-ready`); `ws reclaim` of a recycled one
  refuses `ws/recycled`, and `ws restore` of the old one refuses
  `ws/restore-not-reclaimed` while it is being recycled, and
  `ws/recycle-unfinished` from then until the new one is ready. A failure (not a crash)
  before any removal puts the records back as they were. Every check that
  could refuse later (git's state, the new branch, a stale `index.lock`,
  `HEAD.lock` or branch lock: `ws/recycle-git-locked`, the carried roots) and
  the holder scan run right before the clearing is recorded, and git's state
  is asked again before it is switched; a resume past the clearing runs the
  holder scan again before it touches the tree, and a refusal there changes
  nothing. A refusal in a resumed clearing says `--continue` (the records
  stay), and a branch conflict there says `--abandon` and recycle again with
  another `--branch` (a resume keeps its branch). Changes staged, a
  commit made on a detached HEAD, or an operation started after the recycle
  looked stop it (`ws/recycle-staged`,
  `ws/detached-commits`, `ws/vcs-in-progress`), and so does a HEAD that moved
  since the recycle looked (`ws/recycle-head-moved`), with git untouched. A
  carried-forward root the new commit's `.gitignore` rules would not ignore
  refuses at plan time and again before git is switched
  (`ws/recycle-root-not-ignored`). A file an interrupted removal left at a
  private name is removed by `--continue` only when it is, byte for byte, the
  rescued file missing beside it; otherwise it is named and the run refuses
  (`ws/aside-entry`). `--abandon` after git was touched leaves git as it
  stands, locks the worktree (`git worktree lock`) and says where the branch
  it made, HEAD and the index are, which commits only its detached HEAD
  holds (with the `git branch` that keeps them), which git-ignored files
  that are not build output it holds (`git worktree remove` deletes every
  git-ignored file without asking), and how to drop the rest without losing
  work (never `--force`, never `branch -D`): only while the registration
  carries the lock this abandon just put on it, `rm -- <admin>/locked &&
  git worktree remove <tree>` (ckpt's own lock removed by its admin
  directory, never `git worktree unlock` by path); when ckpt could not lock
  it (locked already, by the owner or by git), no command is printed and
  the tree is the owner's to keep or remove. A registration left behind
  (`ws restore` and the default slot both see it: the slot is skipped); a
  branch the recycle made that has moved since holds work and is left
  (`ws/recycle-branch-moved` from `--continue`).
- **Output.** Text: what was taken, git, how many files were removed,
  written and kept, the carried build output (its size on Windows and macOS;
  on Linux it is counted by name only, which spares reading every file's
  inode), the rescue and the
  command that restores it, the time of each step, notes and tool state.
  `--json`: `schema` (1), `dry_run`, `action` (`recycled` | `abandoned`),
  `workspace` (the new record), `recycled_from` (the old one), `method`
  (`recycle`), `commit`, `branch`, `resumed`, `removed`, `written`, `kept`,
  `rehashed` (files whose content was read again, because their stat had moved
  or says too little; on Windows all that were kept), `synced_files` (files whose
  bytes were made durable before they were placed), `barriers {files,
  directories, filesystems, total}` (the durability barriers the run asked
  for, `fsync` and its kin, from the start of its planning; git's own are not
  counted: a slow run with few of them waited on the disk, not on ckpt),
  `rescue_checkpoints`, `carried {files, bytes, roots}` (`bytes` is `null`
  where it was not measured: on Linux the carried output is counted by name,
  without reading each file's size, so `bytes` is `null` there whenever
  `files` is not 0; elsewhere, and for a run that carries nothing, it is the
  size; the text output then says "size not measured"; count the carried
  output by `files`),
  `considered [{workspace_id, name, path, drift, eligible, code, reason,
  uninspectable}]`,
  `git`, `elapsed_ms` (milliseconds per step: `plan` is the new commit's
  plan, `plan.candidates` counts from the start of planning, so it includes
  `plan`, and `total` is the whole run, planning included), `tool_state`,
  `notes`. `--dry-run` prints the plan
  (`recycle_from`, `drift`, `rescue`, `carried`, `policy`, `considered`,
  `tool_state`) and writes nothing. Exit 0, 1 for a refusal, 3 when the holder
  scan or the tree cannot be read.
- **Not done (v1).** Stale build output is never trimmed; only its size is
  reported.

### When ckpt chooses the route

`ws new` without `--fresh`, `--recycle`, `--recycle-from` or `--path`
(and not on macOS, where recycling is not available yet) decides. Its
fresh plan already reads the registry; when no workspace of the project
is released, that is all it looks at, and a fresh tree costs what it
always did. Otherwise it plans the commit once (no folder for a new tree yet: what
only a new tree needs, such as its default folder, does not stop a
recycle), then the recycle as `--recycle` does (the same checks, the
warmest tree first) and takes a tree only when the estimate
says the recycle pays off:

1. A tree carrying fewer than 16 entries of build output (what its
   policy names: `.ckptignore`, or the [detected build
   output](#detected-build-output)) is never taken: `ws/recycle-no-output`. The count
   decides, the same on every system, never the size, which the plan does
   not always measure: `cargo new` and one `cargo build` already leave 23
   files, and real build output thousands.
2. The extra time of the switch over a fresh tree is estimated from what
   the plan knows: the new commit's entries N, the paths D that differ
   from the tree's commit, the carried entries C, the MiB R to save first that
   no commit holds, and the platform
   (Linux: about 1.2 s + 0.037 ms × N + 0.4 ms × D + 2.5 µs × C + 13 ms × R;
   Windows: about 0.4 s + 0.5 ms × D + 0.081 ms × C + 13 ms × R). These are measured, and change
   as the recycle gets faster.
3. The build a warm tree saves is estimated as `ckpt.buildSeconds`
   (default 20) times the unchanged share, 1 − D/N.
4. The tree is taken when the switch costs less than the build it saves;
   otherwise it is passed over (`ws/recycle-slower`), and the next one is
   judged. A tree whose switch alone, before its build output is counted,
   costs more is passed over without the deep look (no holder scan).
5. A tree that pays off is still passed over (`ws/recycle-ask-first`) when it
   carries [detected](#detected-build-output) output other than Cargo's:
   `node_modules/`, a CMake build, a Python environment, .NET's `bin/` and
   `obj/`, or a cache that another tool tagged. Cargo checks what is in
   `target/` before it uses it; the others may use a package patched by hand or
   an option of the previous agent's as it is. The `route` line names it, and
   `--recycle` takes such a tree. What a `.ckptignore` names is carried on this
   route too: there the owner chose.

`ckpt.buildSeconds` is a git configuration value, so it is set per
project (`git config ckpt.buildSeconds 90` in the project, shared by its
worktrees) or for every project (`--global`): about how long a cold build
takes there, less an incremental one. `0` turns the automatic recycle off:
no released tree is looked at, and nothing is said to be lost.
A value that is not a whole number from 0 to 86400 is ignored and the
reason says so. Build output kept outside the tree but keyed by its path
(`CARGO_TARGET_DIR` under a cache directory) is not counted: the tree
carries none, so ckpt makes a fresh tree; use `--recycle` or
`--recycle-from` for such a project.

Nothing on this route refuses or fails the command: whatever stops the
recycle makes a fresh tree, and the output says why. A tree refused by
its checks (a process uses it, `ws/cannot-tell` for processes the holder
scan cannot inspect without `--sudo-scan` or `CKPT_SUDO_SCAN=1`, ...)
passes over as it does for `--recycle`, with the same `next`; a plan that
fails, a `CKPT_SUDO_SCAN` that is not 0 or 1, and a recycle stopped before
it changed or recorded anything (the last holder scan, say; the recycle
decides that itself while it holds both workspaces' locks) all make a fresh
tree, whose `considered` row for that tree carries what stopped it, with
`next` as above. A
recycle stopped after it changed the tree is interrupted as any recycle is
(`--continue`, `--abandon`): that refuses. `--recycle` and
`--recycle-from` take a tree whatever the estimate says.

Every `ws new` document (and `--dry-run`'s) has `route: {taken, by,
reason, estimate, warm_build_lost, considered, next}`: `taken` is
`recycled` or `fresh` (for `--dry-run`, what would be taken), `by` is
`ckpt` when it chose and `flag` when `--fresh`, `--path`, `--recycle` or
`--recycle-from` did, `reason` says why in words (with the estimate),
`estimate` is the taken tree's (`null` otherwise), `warm_build_lost` is
`true` when released trees were there and one was refused by a check
rather than passed over, `considered` lists the trees
looked at, and `next` what would let a refused recycle go ahead. A
`considered` row has `estimate` (or `null`): `{tracked, drift,
carried_files, carried_bytes, rescue_bytes, gap_ms, saving_ms, build_seconds,
build_seconds_configured, verdict}`, `verdict` `pays`, `no-output` or
`slower`, `carried_*` and `rescue_bytes` `null` when the tree was passed over before its
deep look, and `carried_bytes` `null` too when the plan did not measure the
sizes (they are reported where known, never decided on). A row passed over has the code
`ws/recycle-no-output`, `ws/recycle-slower` or `ws/recycle-ask-first`; its `eligible` is `true` when
every check passed first and `null` when it was passed over before its
checks ran (whether they would have refused it is not known). A row a check
refused is `eligible: false`. A recycle plan's
document has the taken tree's `estimate` too. The text output has one
`route` line (`route    recycled, ckpt's choice: ...`, `route    fresh:
--fresh asks for one`); an explicit `--recycle` that found nothing keeps
its `recycle` line and document, as described above. `--continue` and
`--abandon` print no `route`: they finish or undo the run as it was recorded.

## Bringing a workspace back: `ws restore`

`ckpt ws restore <workspace> [--to <dir>] [--name <name>] [--files-only] [--dry-run | --yes]`
is the way back from `ckpt ws reclaim` (and from the purge of `ws reclaim
--stale`): park, then unpark. The protocol and its crash seams are in
`checkpoint_workspace::restore`; the hazards are H139-H143 in
[HAZARDS.md](HAZARDS.md#workspace-restore-ws-restore).

- **Which workspaces.** A `reclaimed` record, a `recycled` one (its tree
  went to another workspace: restore it with `--to`), or a `restoring` one a
  run that stopped left (the next run resumes or finishes it); one let go of
  goes back to the state it came from. A quarantined or held
  workspace still has its tree in the trash area: refused with
  `ws/restore-quarantined`, `--move-back` returns it as it is. An ordinary
  reclaim that has not finished refuses `ws/restore-reclaim-unfinished`, a
  `damaged` one `ws/reclaim-damaged`, a ready one `ws/restore-not-reclaimed`.
  A workspace whose `ws run` session is still running refuses
  `ws/session-active` (an ended session is cleared).
- **From what.** The checkpoints the reclaim recorded as its verified rescue
  (`reclaim.rescue_checkpoints`): usually one; more when files changed while
  its delete was under way and a later checkpoint saved what was left. They
  are restored as one tree, their union, the later checkpoint winning where
  both hold a path (so a file a still-running writer deleted, or the old name
  of one it renamed, between them comes back as well: look before building
  on it) (`ws/restore-split-conflict` when they cannot be one tree,
  with the by-hand commands). Every object is read back and re-hashed before
  anything is written (`ws/rescue-unverified` otherwise, `--dry-run`
  included), and the first checkpoint must hold exactly the files and bytes
  the reclaim recorded saving, and the last must be the reclaim's tip
  (`ws/restore-rescue-mismatch`). A record from before the list was kept has
  intent-time counts: fewer files than recorded refuses, more is a caution in
  the plan. A record from
  before the list was kept, whose note tells of a split, refuses
  `ws/restore-split-rescue`.
- **Where.** The recorded path, or `--to` (relative to the working
  directory), judged where it really leads (its parent made canonical): a
  recorded path that now leads elsewhere, through a symlink put on it,
  refuses `ws/restore-parent-moved`, printing the `--to` command that says it is
  meant. A parent made again at the same real path (another directory than
  the reclaim recorded) is accepted, with a note, when it is yours; otherwise
  the same refusal. It must not
  exist, or be an empty directory that is not a mount point, which the tree
  then takes the place of in one step, only if it is still empty
  (`ws/restore-target-exists`; one holding a workspace marker refuses
  `ws/restore-target-adopted`, naming it). Its parent must exist
  (`ws/restore-no-parent`: nothing creates parents) and not be one another
  user can rename in: owned by you or root, and not writable by everyone
  unless sticky (`ws/restore-parent-unsafe`). It may not be the path of,
  lie inside, or hold another live workspace, its restore target or its
  trash area (`ws/restore-path-claimed`, `ws/restore-inside-workspace`,
  `ws/restore-contains-workspace`), nor sit in a trash area
  (`ws/restore-inside-trash`), nor overlap the store
  (`ws/restore-inside-store`); these compare real paths, case-folded where
  the filesystem folds. The one nesting allowed: a workspace adopted inside
  another comes back to its own path inside that same workspace. `--name` gives it another
  name when its own was taken since (`ws/restore-name-taken`).
- **How.** Under the workspace's restore lock (`workspaces/.restore-<id>.lock`;
  a second restore of it refuses `ws/restore-busy`) and the store lock, the
  record becomes `restoring` and the head's rescue stamp comes off in the
  same turn (GC retention never closes an unstamped workspace head). The
  tree is built in a private container `<parent>/.ckpt-restore-<id>-<rand>/`
  (mode 700, named in the record before it is made), compared with the
  checkpoint exactly (nothing ignored, every file re-hashed, modes and links,
  nothing extra: `ws/restore-verify-failed`), made durable with one
  filesystem barrier, given a marker with a fresh nonce, and renamed into
  place with a rename that replaces nothing but the empty directory of the
  plan, between held directories. A target that appeared or was filled
  meanwhile wins (`ws/restore-target-appeared`). Then
  the record is `ready` at the target with the same workspace id, the fresh
  nonce, no release and no session, and `restore` keeps what was done
  (`phase: done`).
- **Git.** A linked worktree whose branch still points at the recorded
  commit, and is checked out nowhere, is registered again, the way `ws new`
  registers (no `git worktree add` or `repair` runs): a private
  registration under `<common>/ckpt-staging/`, its index from `git
  read-tree` of the commit (no file is written; `git status` shows the
  edits the tree had), locked with the restore's nonce, fingerprinted in
  the record and published with one rename that replaces nothing; then the
  verified tree is placed behind the same `placing` sentinel, the record
  becomes `ready` and the lock is removed last. Hooks are off for those
  calls and nothing hashes the working files, so no filter runs. A rerun
  asks what `ws new --continue` asks (the same state table): the restore's
  own registration is taken up while it is proven the restore's (its
  exact lock, the two-way link, the planned ref and commit, the marker);
  a branch that moves before the registration is published stops it
  (`ws/restore-branch-moved`, nothing published);
  anything else (the owner's own worktree or `git init`, a moved HEAD, a
  tree moved or replaced) refuses `ws/restore-not-ours` and names only
  `--abandon`; another `--to` than the one it began with refuses
  `ws/restore-path-differs`; a tree still in the staging with the target taken refuses
  `ws/restore-placing-blocked`, both kept; another worktree that has the
  branch checked out refuses `ws/restore-branch-in-use`. Otherwise (`git.kind:
  files_only`: the branch moved on or is checked out elsewhere, the
  repository is gone) the files come back alone, git left exactly as it
  is and described in words; no re-attach command is printed. When git
  cannot say whether the commit is there (it reports an unreadable object
  as missing, so "missing" is never taken for gone), the restore refuses
  `ws/restore-git-unanswered` and names `--files-only`: with it, git is
  not asked and the files come back alone (`files_only`). A repository
  `ws new` does not register (reftable, a `gitdir:` conditional include,
  sparse checkout, a partial clone, a promisor remote) refuses `ws/restore-ref-storage`,
  `ws/restore-conditional-config` or `ws/restore-unsupported-repository`;
  `--files-only` restores its files. `--files-only` on a restore an earlier
  run left part way through putting git back (it had built a
  registration) refuses `ws/restore-files-only-in-flight` and changes
  nothing: `ckpt ws restore <ws> --abandon` lets go of that run first,
  then `--files-only --yes` restores the files without git. A standalone clone's `.git` was never
  rescued: nothing makes one up, and no re-clone commands are printed: the
  detail names the remote, the branch and the commit, and says the tree is
  plain files. A reclaim recorded by an older binary has no branch or
  commit: files only.
- **Not restored.** What `.ckptignore` names (never rescued), empty
  directories, directory modes, ownership, extended attributes, timestamps.
- **Interrupted.** A run killed before the rename leaves the target as it
  was and the record `restoring`; the next run starts a new attempt and
  names the container the killed one left, with `rm -rf -- <path>`: look
  first, because changes made inside its `tree` are not looked for. Nothing
  removes another run's staging for you, and nothing is placed from one that
  an earlier restore left. Nor is the tree placed from a container that others
  can write in by then (`fs/private-dir-changed`): it is kept, and `--abandon`
  lets go of the restore. Once a restore has named the Git registration it will
  make, another `--to` is refused (`ws/restore-path-differs`). The folder that the target is in is
  looked at again before the registration is published and right before the
  rename: moved, or with a link in its place, the restore stops
  (`ws/restore-parent-moved`). A run killed after the rename left
  the whole verified tree; the next one recognises it by its identity
  (device, inode and birth time) and the operation's nonce, and finishes git
  and the record. One that placed files without git is finished without git,
  which is asked nothing. A tree placed with no git is placed behind the same
  `placing` sentinel: a container holding it, or holding a tree after the
  record says placed, is described, never named for removal. A failure
  that is not a crash removes this run's own
  container (through its handle, never across a mount) and puts the record
  back to `reclaimed` with the rescue stamped again. `ckpt ws list` shows
  `RESTORING`. `ws reclaim`, `ws adopt` of its target, `ws save`, `ws run` and
  `ws release` refuse a restoring workspace; a stale run skips it. A git
  step on the restore's own registration that fails part way keeps the
  record `restoring` with its lock (`ws/restore-git-unfinished`), never
  `ready` around a half-done git; the next run takes it up. A git that
  died or could not run while the plan asks it something (is the commit
  there, is the branch, which worktrees hold it) is never taken for an
  answer: the restore refuses (`ws/restore-git-unanswered`) and changes
  nothing. A
  `restoring` record is written as registry schema 2, which a ckpt that
  predates `ws restore` lists as damaged and does not touch.
- **Letting go.** `ckpt ws restore <ws> --abandon` decides from the same
  state table as a rerun. Before anything was public it removes the
  restore's private registration (and a published one still byte for
  byte what it recorded, the target absent); after, it places a tree still
  in the staging at a free target, removes only the restore's own lock
  from any registration it made (by admin directory; one it cannot remove
  keeps the record `restoring`, `ws/restore-git-unfinished`, with `rm --
  <admin>/locked`) and its own marker, and describes the rest in words.
  Then it puts a `restoring` record (one that stopped, or one whose
  operation an older ckpt dropped: `ws/restore-record-damaged`) back to
  `reclaimed` and stamps its rescue again. It deletes nothing that may have
  been public and names any staging left, with the command that removes it
  only when ckpt can see that the container is its own and holds nothing
  else: not one that can hold a tree which stood at its target, that cannot
  be read, that is not yours or not private any more (mode 0700), that holds
  something beside the tree, or whose place a link or a file took. The plan
  and the report of a restore keep to the same rule. That the repository is
  gone, or the container cannot be read, does not stop it. It
  prints what it did and left; with `--json`, `notes` has the same words, `kept`
  the containers that can hold files of yours, and `leftovers` those that are
  ckpt's alone. A restore with no git is refused
  (`ws/restore-placed`) while the tree an earlier run placed stands at the
  target: finish that with `--yes`.

`--dry-run` prints the plan (the document is
`checkpoint_workspace::restore::RestorePlan::to_json`: `verdict`, `target`,
`target_state` (`absent`, `empty_dir`, `placed`, `taken`, `unknown`),
`checkpoint`, `git`, `blockers`, ...) and writes nothing;
without `--yes` the plan is printed and refused (`ws/restore-needs-yes`).
`--yes --json` prints `RestoreReport::to_json` (`action: restored`, the
ready `workspace`, `git: { kind, detail, commands }`, `leftovers`). Exit 0,
1 for a refusal, 3 when something could not be read.

## Agent sessions: `ws run`

`ckpt ws run <workspace> -- <command> [args...]` runs the command in the
workspace's tree inside a systemd user scope of its own
(`ckpt-ws-<workspace id>-<random>.scope`; see
[HAZARDS.md](HAZARDS.md#agent-sessions-ws-run-released-by-the-operating-system)).
Everything after `--` is the command, verbatim. The command keeps stdin,
stdout and stderr; ckpt's own lines go to stderr; the exit code is the
command's (1 when a signal ended it). There is no `--json` document, since
stdout is the command's: `--json` before `--` is refused (`cli/usage`). Before it starts, the record gets
`session` (`unit`, `started_at`) and loses `released_at`.

While systemd has the scope with any process in it, `ws reclaim --stale`
skips the workspace (`stale/in-session`). When systemd no longer has it, the
session has ended and the workspace counts as released: `ws run` records
that when its command returns and the scope is empty, otherwise the next
acting stale run does (a report writes nothing; `ws list` shows the session).
A look at systemd that fails is `stale/session-unknown` (cannot tell).

The session is live from the moment it is recorded: the `ckpt ws run`
process is part of it (`session.runner`, pid and start time) until its
command returns, so the moment before systemd has created the scope is in
session too. A command that never started (systemd-run failed, the command
was not found: exit 127; a file that is not executable, or whose `#!`
interpreter is not: exit 126) records nothing, and the earlier release is
put back unless `ws release` or `--undo` was given meanwhile. A command
that started is a session whatever its exit status: a shell that exits 127
because its last command was not found has ended a session, a release.
`ws release --undo` also takes back the release an ended
session implies, and during a running session it keeps the workspace after
the session ends (`session.keep`; `ws release` again undoes that). A stale reclaim that finds the session or the release changed since
it judged the workspace refuses before writing (`ws/stale-changed`).
Processes that tmux, `systemd-run` or a container runtime start outside the
scope are not part of the session (HAZARDS H118).

Refusals: `ws/run-unsupported` (no reachable user systemd), `ws/not-ready`
(a quarantined or held workspace names `--move-back`; one being created,
`creating`, is refused too), `ws/marker-mismatch`
(the tree is missing, moved or not this workspace's), `ws/session-active`
(a session is still running), `ws/cannot-tell` (whether the earlier session
ended cannot be told), `ws/run-failed` (systemd-run could not be
run; nothing is recorded). `--wait` is refused (`cli/usage`): it is Windows'.

### `ws run` on Windows

The command runs in a job object that `ckpt ws run` creates and holds and is
not a member of (HAZARDS W63 to W66). Everything the command starts is in the
job, and cannot leave it (`CREATE_BREAKAWAY_FROM_JOB` is refused). When the
last handle of the job closes, which happens when `ckpt ws run` ends, however
it ends, Windows ends every process in it. So the session is live exactly
while `ckpt ws run` is:

- The record's `session` has `unit` `job:<random>` (the job has no name),
  `runner` (pid and creation time of `ckpt ws run`) and `boot` (the
  installation id and the time this boot began, which setting the clock does
  not move).
- The runner alive is in session; gone in the same boot is ended (the next
  look records the release). A record with such a session is written with
  schema 3, so ckpt 0.1.1 and older list it as damaged and leave it alone
  ([STORE-FORMAT.md](STORE-FORMAT.md) §12); without one it is schema 1 again.
- Recorded in an earlier boot of this machine, with its runner shown gone:
  cannot-tell, never ended, since a copy of this machine (a cloned VM, an
  image that was not generalized) has the same installation id and could
  share the store over a network folder; nothing here tells the two apart.
  A plain `ckpt ws release <ws>` clears it on your say-so, in the same update
  that records the release ("the session recorded by `ckpt ws run` in an
  earlier boot of this machine (…) was cleared on your say-so";
  `session_cleared` in `--json`); `ws release --undo` keeps the workspace and
  clears only a session shown to have ended in this boot, never an earlier
  boot's or one whose end cannot be told. A
  reclaim (plain or stale) clears the ended session it judged in the update
  that moves the record on, so a reclaimed or quarantined record keeps none.
  A runner that cannot be asked about, or whose
  creation time cannot be read, a `runner` or `boot` that is not understood,
  another installation's session, or Linux's: cannot-tell in any boot, and
  nothing clears it.
- When the command returns, what it left running is named on stderr and
  ended, and the workspace is released. With `--wait` (Windows only) ckpt
  waits for it instead; a Ctrl-C while it waits ends it.
- Ctrl-C and Ctrl-Break while the command runs are the command's: ckpt goes
  on, and records the end when the command returns. Before the command
  exists, a Ctrl-C ends ckpt (exit `0xC000013A`) and leaves nothing recorded:
  at once before ckpt begins to record the session, and, while it records it
  (it may be waiting for the store lock), once it has, taking it back first.
  A console closed while the session is recorded waits the same way. A
  closed console, a logoff or a
  shutdown: ckpt ends the job and records the end before Windows ends ckpt
  (it waits for the store lock 1.5 s at most then: Windows ends a console
  program 5 s after it is told; an end not recorded is read as one once ckpt
  is gone). Should Windows refuse ckpt its console handler, ckpt says so and
  goes on: Ctrl-C then ends ckpt along with the command.
- The program is found as `cmd.exe` finds it, said out loud: a name with a
  folder (`.\tools\x`, `C:\bin\x.exe`) is that file, a relative one in the tree; a
  bare name is looked for in each folder of `PATH` in order, never in the
  tree. A name whose extension is in `PATHEXT` is taken as it is; any other
  is tried with each extension of `PATHEXT`. The first file found decides:
  an `.exe` or `.com` runs; a `.bat` or `.cmd` is refused
  (`ws/run-unsupported`: `cmd.exe` reads their arguments by rules of its own,
  CVE-2024-24576; `ckpt ws run <ws> -- cmd /c <script> ...` takes that on
  yourself); anything else exits 126; nothing found exits 127. Only absolute
  folders of `PATH` are searched: a relative one (`.`, `bin`, `\bin`,
  `C:bin`) would be the tree's or ckpt's own. A `PATHEXT` that lists no
  extension is taken as its default, and an explicit `.exe`, `.com`, `.bat` or
  `.cmd` is known whatever `PATHEXT` says. A name relative to a drive's current
  folder (`E:tool.exe`) is refused (`cli/usage`), and a `:` anywhere else
  names a stream, not a program (127). A program path over 259 characters, or
  a workspace folder over 258, is refused (`ws/run-unsupported`): ckpt is not
  long-path aware, and `CreateProcess` takes no longer ones. None of these
  records a session: everything that can refuse does so before the session is
  recorded. Programs that npm installs (`codex`, say) are often `.cmd`
  files: run the `.exe` they start, or go through `cmd /c`.
- Each argument reaches the command as typed (quoted for the C runtime's
  reading; `%` and `$` mean nothing).
- The exit code is the command's, as Windows gives it (a command that Ctrl-C
  ended exits `0xC000013A`).
- `ws list`, `--stale` and the refusals say `running in job:<…>`: only the
  runner can count the job's processes.
- Refusals on Windows also: `ws/run-unsupported` when ckpt cannot read its
  own process's creation time, or this machine's installation id or boot
  (without them a later look could not tell whether the session ended);
  `ws/run-failed` when `CreateProcess` fails other than "not found" (127) or
  "not a program" (126), after taking the beginning back.
- Work the command hands to COM, WMI, the Task Scheduler or a service is not
  in the job (HAZARDS W64): the holder scan and the idle time still apply.

With `--released-only`, a workspace that passes every check except its
release is reported `approve` (`ASK` in text): `ckpt ws release <workspace>`
approves it, and the next acting run takes it. The hourly run is
`ckpt ws reclaim --stale --yes --released-only --sudo-scan`.

### Installing the holder-scan helper

Run this as the Linux account that will use `--sudo-scan`:

```sh
ckpt ws setup-holder-scan
```

The command prints the build and install commands for the helper and a
sudoers drop-in that allows your account to run that binary. Both name the
path `sudo` will be handed: `CKPT_HOLDER_SCAN` when set, otherwise
`/usr/local/libexec/ckpt-holder-scan`, fully resolved once an installed helper
passes the checks below. The path must be absolute and use only letters,
digits, `/`, `.`, `_` and `-`, which every sudo reads the same way unescaped;
otherwise setup refuses `cli/usage` (exit 2). It emits the unquoted account name when it is in
the literal subset accepted identically by classic sudo and sudo-rs (ASCII
`[A-Za-z_][A-Za-z0-9._-]*` with an optional single trailing `$`, at most 32
bytes, and not a sudoers alias or keyword) and falls back to `#<uid>`
otherwise, keeping the `# Account UID: <uid>` comment. Follow the printed
instructions from a checkpoints source checkout, then run the setup command
again. It checks the helper selected for scanning (`CKPT_HOLDER_SCAN` when set,
otherwise the default path) with `sudo -n -l` and verifies passwordless
invocation without using cached credentials. It exits 3 if setup cannot be
confirmed. Each check is printed with its outcome (`ok`, `MISSING`,
`cannot tell (...)`, or `not checked` after an earlier one failed), in order:
the helper is installed at the configured path; it and every directory on
its path are owned by root and writable by no one else; `sudo -n -l` lists
it; sudo runs it without a password. The `Setup check failed (...)` line
names the first that did not pass. After it succeeds, pass `--sudo-scan` to
stale reclaim or recycle.

The helper answers only for a canonical directory owned by the caller. For
each requested PID whose `/proc/<pid>` directory and four UID fields belong
to the caller, it reports whether a working directory, root, open file, or
mapping holds that tree. The output contains the PID and verdict. A PID
whose inspection fails or whose identity changes stays cannot tell. The
helper accepts distinct decimal PIDs and limits each `maps` read to 64 MiB.

`ckpt` resolves the helper path component by component from `/` (capped at 40
symlink hops), resolving `..` against the resolved path. Every traversed
directory must be owned by root with no group or other write access, every
followed symlink must be owned by root, and the resolved final
`ckpt-holder-scan` must be a root-owned regular file with no group or other
write access. `sudo` is then invoked with that fully resolved path. Upgrade
an installed helper by rebuilding and reinstalling it with the commands printed by setup.

### Making `--sudo-scan` the default

`CKPT_SUDO_SCAN=1` in the environment is a standing opt-in to `--sudo-scan`
for the verbs that scan for holders (`ws new --recycle`, `--recycle-from`,
`--continue` of an interrupted recycle, `ws reclaim --stale` and
`cleanup` preview, interactive review and apply) on Linux. Unset, empty
or `0` leaves it off. These verbs refuse other values (`cli/usage`, exit 2).
Other operations including `cleanup history`, `cleanup inventory`, `--abandon`,
plain `ws new` and `ws reclaim <workspace>` ignore the setting. `--sudo-scan` on the command line
wins over the variable, even over a value that would be refused. sudo is never run
without the flag or this variable, and with either it is only ever
`sudo -n` (no password prompt) of the trusted helper. Set it once
`ckpt ws setup-holder-scan` passes, for example in the environment of an
agent fleet or of the hourly stale run.

## Root identity

A checkpoint records `root_id`, and `restore-files`, `load`, `take` and the
workspace policy inheritance above refuse a directory whose identity differs
(`files/root-mismatch`; `--accept-different-root` overrides it for a restore).
The identity is `r2-` plus 32 hex characters of sha256 over the canonical
path as the filesystem reports it, with no case folding: a false "same root"
must be impossible, while a false "different root" only costs the flag.
Case-insensitivity belongs to a volume, not an OS, so nothing is folded by OS.
On Windows `canonicalize` returns the on-disk casing, so case variants of one
directory agree; on macOS a variant spelling may get a different identity,
which is the safe direction (not run on either platform).

Stores written by earlier versions carry a legacy 32-hex identity that
lowercased the path, and so also named every case-variant sibling. It never
equals a current identity: a restore into any directory needs
`--accept-different-root`, and a project whose head carries one lends
no `.ckptignore` ("saved by an older version, save the project again") until
the next save records the current identity.
