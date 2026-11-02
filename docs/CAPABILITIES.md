# Current capabilities

The supported ordinary workflow is [save and fresh-output recovery](SUPPORTED-WORKFLOW.md).
An implemented command, a successful fixture, and a supported deployment are different
claims. This table describes public behavior; the hazard register remains authoritative
for individual failure cases.

| Capability | Availability and boundary |
| --- | --- |
| Ordinary save and independent recovery | Linux; ordinary NTFS commands on Windows. Selected file bytes, with the documented metadata and size limits. No atomic snapshot of active writers. |
| Workspace adopt, status, list, save | Linux. Workspace heads are separate from the project head. Windows workspace commands refuse. |
| Reference workbench | Local Linux loopback interface for ordinary save, status, history and fresh file recovery; inactive lifecycle states remain explicit. [Launch and limits](../scripts/reference_gui/README.md). |
| Legacy reclaim | Available, experimental. H101 accepted (hostile same-user process only); H76 has documented residual limits (H75 is closed). Plans are advisory, do not verify writer quiescence, and do not select a protected broker. |
| Agent sessions and release (`ws run`, `ws release`) | Linux, experimental. `ws run` needs a reachable user systemd and has no fallback; processes started outside its scope are not in the session (H118). It has no `--json`. `ws release` changes the registry record only. |
| Stale reclaim (`ws reclaim --stale`, `--move-back`) | Linux, experimental. Cooperating agents under one account only. Rescue, quarantine, `--grace` (24h), and a purge-time content comparison; a changed tree is held. H107 and H111 open; H108 (the H76/H101 instant before unlink) accepted. `--sudo-scan` is needed to inspect the user's non-dumpable processes. No timer ships. [Safety model](HAZARDS.md#agent-box-reclaim-ws-reclaim---stale-the-v1-safety-model). |
| In-place load, take, restore-files | Implemented, with the documented Linux H101/H76 limitations and separate Windows limits. Fresh-output recovery is the recommended recovery workflow. |
| Protected broker, linked-worktree retirement and managed lifecycle | Removed from main: the prototypes (never enabled by the shipped CLI) are archived at tag `archive/prototypes-2026-11-02`. Ordinary `gc` still refuses a store carrying a broker pin marker or registry, and ordinary `ws reclaim` still refuses a workspace recorded by the linked prototype. |
| Native Git reader | Experimental consumer qualification; ordinary workspace Git subprocess callers have not all been replaced. |
| macOS | Runtime filesystem operations refuse; support deferred. |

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

### Narrow native Git reader integration

Workspace saves read the optional initial Git HEAD annotation in process, with
no subprocess fallback. Reader refusal or an unborn HEAD leaves that annotation
absent. The query uses a 250 ms per-call deadline and an 8 MiB managed-payload
account (not an RSS limit). It does not establish that Git and working files were
captured atomically, verify object existence, or authorize deletion. Full ordinary
VCS assessment still uses its existing implementation; H104/H105 and broad reader
performance/platform admission remain open.
