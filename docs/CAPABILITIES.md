# Current capabilities

The supported ordinary workflow is [save and fresh-output recovery](SUPPORTED-WORKFLOW.md).
An implemented command, a successful fixture, and a supported deployment are different
claims. This table describes public behavior; the hazard register remains authoritative
for individual failure cases.

| Capability | Availability and boundary |
| --- | --- |
| Ordinary save and independent recovery | Linux; ordinary NTFS commands on Windows. Selected file bytes, with the documented metadata and size limits. No atomic snapshot of active writers. |
| Workspace adopt, status, list, save | Linux. Workspace heads are separate from the project head. Windows supports `ws new` (in a folder of a local NTFS volume that is not case-sensitive and not kept by a sync client such as OneDrive; `--continue`, `--abandon` and `--sync`: HAZARDS W54 to W57), `ws adopt` (of a folder that passes the same rules and that nobody else owns a part of, HAZARDS W47), `ws save`, `ws list`, `ws status`, `ws path`, `ws release`, `ws forget`, `ws verify`, `ws restore` and `ws reclaim` (see their rows). macOS supports `ws status`, `ws list` with optional `--status` and `--all`, `ws path <name\|id>`, `ws release` with optional `--undo`, `ws forget`, and `ws verify` for an unsynced APFS workspace. |
| [Project registration and cleanup](CLEANUP-PLAN.md) | Linux, experimental. On-demand inventory of linked Git worktrees with or without a store. Only selected worktrees can be quarantined. A preview gives estimates. Excluded build output is removed without rescue. |
| Linked worktree protection (`protect`) | Linux, experimental. Discovers Git worktrees created by any app. Status reports detected changes. Add `--verify` to check the saved files of up-to-date trees. Writing requires [schema 3.0](UPGRADING.md). Protection alone grants no permission to clean up a tree. |
| A copied project (`ws forget`) | Linux, Windows and macOS, experimental. In a copy of a project no command changes the first project's workspaces (HAZARDS H199). `ws forget <name\|id>` or `--all-foreign`, with `--yes`, drops the copy's records of them and nothing else; what the copy has saved of them stays, and is kept as long as before. Refused for a project's own workspaces, and where it cannot be told whose one is. |
| Workspace creation and recycling (`ws new`, `ws new --recycle`) | Linux, experimental. Builds a linked Git worktree from the store and registers it with Git itself (no `git worktree add`). Not yet faster than `git worktree add` in its default durable mode. Recycling reuses a released tree's path and build output after saving the previous owner's files; it has not shown a speed advantage over reusing a plain Git worktree at the same path. [Workflow](LINUX-RECYCLE-WORKFLOW.md). On Windows a commit whose files Git converts (CRLF) is not recycled into, nor a tree that a program has open, that holds named data streams or that another account owns a part of ([CLI.md](CLI.md#ws-new---recycle-on-windows), HAZARDS W58 to W62). macOS supports fresh unsynced Git checkout when the destination, store and Git common directory are each on APFS. An interrupted run preserves its artifacts and reserves the name until recovery is available. |
| Workspace restore (`ws restore`) | Linux and Windows, experimental. Rebuilds a reclaimed tree from its verified rescue beside its old path and renames it into place. On Windows nothing at the target is replaced, the tree comes back private, and a rescue that Windows cannot hold as it was saved is refused (HAZARDS W51 to W53). |
| Reference workbench | Local Linux loopback interface for ordinary save, status, history and fresh file recovery; inactive lifecycle states remain explicit. [Launch and limits](../scripts/reference_gui/README.md). |
| Legacy reclaim | Available, experimental. H101 accepted (hostile same-user process only); H76 has documented residual limits (H75 is closed). Plans are advisory, do not verify writer quiescence, and do not select a protected broker. Linux, and on Windows `ws reclaim <workspace>` with `--dry-run`, `--yes` and `--keep-branch`: a tree that a program uses is refused, and the workspace comes back with `ws restore` (HAZARDS W39 to W42). |
| Agent sessions and release (`ws run`, `ws release`) | Experimental. `ws run` requires a reachable Linux user systemd, or on Windows runs the command in a job object that `ckpt ws run` holds: what the command leaves running is ended when it returns (`--wait` waits for it), a `.bat` or `.cmd` is refused, and a session from an earlier boot of the machine is not read as ended until a plain `ws release` clears it on the person's say-so (HAZARDS W63 to W66). An ordinary `ws reclaim` refuses a workspace whose session runs or cannot be told ended, on every system. Processes started outside its scope or job are excluded (H118, W64). `ws release` also runs on Windows and macOS. On macOS it writes only the APFS store's registry, leaving Git locks in place and preserving recorded sessions on undo. |
| Stale reclaim (`ws reclaim --stale`, `--move-back`) | Linux and Windows, experimental. Cooperating agents under one account only. Rescue, quarantine, `--grace` (24h), and a purge-time content comparison; a changed tree is held. H107 and H111 open; H108 (the H76/H101 instant before unlink) accepted. On Linux `--sudo-scan` is needed to inspect the user's non-dumpable processes. On Windows a tree counts as idle only when the volume's change journal shows it, no tree with named data streams is taken, and a purged one comes back with `ws restore` (HAZARDS W43 to W46). No timer ships. [Safety model](HAZARDS.md#agent-box-reclaim-ws-reclaim---stale-the-v1-safety-model). |
| In-place load, take, restore-files | Implemented, with the documented Linux H101/H76 limitations and separate Windows limits. Fresh-output recovery is the recommended recovery workflow. |
| Protected broker, linked-worktree retirement and managed lifecycle | Removed from main: the prototypes (never enabled by the shipped CLI) are archived at tag `archive/prototypes-2026-11-02` in the private archive. Ordinary `gc` still refuses a store carrying a broker pin marker or registry, and ordinary `ws reclaim` still refuses a workspace recorded by the linked prototype. |
| Native Git reader | Used in process by `ws new` and recycling (commits, refs, trees and blobs) and for the HEAD annotation on workspace saves. Other workspace Git queries, including index comparisons, still run `git`. |
| macOS | Experimental, APFS on macOS 15 or later. Supports `init`, `save`, `load`, `restore-files`, the history commands (`undo`, `redo`, `fork`, `delete`, `overwrite`), `gc`, the reading commands (`log`, `heads`, `journal`, `show`, `graph`, `diff`, `size-report`, `verify`, `ids`, `reachability`) and the workspace modes above. Other commands and workspace modes refuse `cli/unsupported-on-macos` before store discovery. Store writes, restore destinations, and fresh workspace creation and verification require APFS. `gc --dry-run` can read an existing store on another filesystem. CI tests both APFS case modes on Apple silicon and Intel. |

## Performance evidence

The merged checkpoint-plus-workspace-tag composition removes one ownership cycle;
the registry update remains separate. Retained synthetic ordinary-workspace results
showed approximately 61–70 ms paired improvement. The subsequent Gitea comparison
showed approximately 25–27 ms paired improvement but missed its predeclared
consistency requirement; installation was withheld. A later single-slot worker-wake
candidate missed its acceptance rule and remains unmerged.

Those local results do not establish cold-cache, tail, Windows-workspace, or protected
retirement performance. New optimization work should follow a demonstrated miss in
the intended workflow, using [the performance protocol](PERFORMANCE.md), rather than
reopening rejected candidates or comparing against the old metadata-only save shortcut.

### Native Git reader integration

`ws new` and recycling resolve the commit, walk its tree and read blobs in
process through the reader. Workspace saves read the optional initial Git HEAD
annotation in process, with no subprocess fallback. Reader refusal or an unborn HEAD leaves that annotation
absent. The query uses a 250 ms per-call deadline and an 8 MiB managed-payload
account (not an RSS limit). It does not establish that Git and working files were
captured atomically, verify object existence, or authorize deletion. Full ordinary
VCS assessment still uses its existing implementation; H104/H105 and broad reader
performance/platform admission remain open.
