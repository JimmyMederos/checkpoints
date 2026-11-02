# Current capabilities and managed-workspace milestone

The supported ordinary workflow is [save and fresh-output recovery](SUPPORTED-WORKFLOW.md).
An implemented command, a successful fixture, and a supported deployment are different
claims. This table describes public behavior; the hazard register remains authoritative
for individual failure cases.

| Capability | Availability and boundary |
| --- | --- |
| Ordinary save and independent recovery | Linux; ordinary NTFS commands on Windows. Selected file bytes, with the documented metadata and size limits. No atomic snapshot of active writers. |
| Workspace adopt, status, list, save | Linux. Workspace heads are separate from the project head. Windows workspace commands refuse. |
| Reference workbench | Local Linux loopback interface for ordinary save, status, history and fresh file recovery; inactive lifecycle states remain explicit. [Launch and limits](MANAGED-WORKFLOW.md). |
| Legacy reclaim | Available, experimental. H101 accepted (hostile same-user process only); H76 has documented residual limits (H75 is closed). Plans are advisory, do not verify writer quiescence, and do not select the protected prototype. |
| Agent sessions and release (`ws run`, `ws release`) | Linux, experimental. `ws run` needs a reachable user systemd and has no fallback; processes started outside its scope are not in the session (H118). It has no `--json`. `ws release` changes the registry record only. |
| Stale reclaim (`ws reclaim --stale`, `--move-back`) | Linux, experimental. Cooperating agents under one account only. Rescue, quarantine, `--grace` (24h), and a purge-time content comparison; a changed tree is held. H107 and H111 open; H108 (the H76/H101 instant before unlink) accepted. `--sudo-scan` is needed to inspect the user's non-dumpable processes. No timer ships. [Safety model](HAZARDS.md#agent-box-reclaim-ws-reclaim---stale-the-v1-safety-model). |
| In-place load, take, restore-files | Implemented, with the documented Linux H101/H76 limitations and separate Windows limits. Fresh-output recovery is the recommended recovery workflow. |
| Protected linked-worktree retirement | Opt-in Linux/ext4 examples, fresh separately owned managed environment only. See [prototype contract](LINKED-WORKTREE-PROTOTYPE.md). |
| Native Git reader | Experimental consumer qualification; ordinary workspace Git subprocess callers have not all been replaced. |
| macOS | Runtime filesystem operations refuse; support deferred. |

## Managed milestone contract

Create a managed workspace, work in it, save it, retire it, interrupt retirement
at supported boundaries, recover its working files and Git state, and resolve
each supported interruption through documented operations. A preserved outcome
must never be reported as successful deletion or allocated disk space reclaimed.

The implementation sequence is:

1. Enforce recovery destination protection, align workspace saved-status semantics,
   and expose the exact availability and limitations of destructive commands.
2. Establish a writer-handover contract and finite, retry-safe resolution of
   interrupted managed retirement, including intentional retained archives.
3. Qualify representative managed workspaces with actual resource accounting and
   bounded rescue-verification cost. Increasing fixture constants is insufficient.
4. Integrate the native reader in small, independently qualified consumers.
5. Provide a reference GUI over the established command contract, showing saved
   versions, exclusions, recovery destinations, and incomplete/preserved operations.

Completion evidence must bind source and artifacts, exercise normal and interrupted
paths, compare recovered bytes and supported metadata, verify usable recovered Git
state, and show that ambiguous effects are not relabeled successful. Process-kill
tests do not establish power-loss durability. Neither warnings nor process scans
prove that retained file descriptors, mappings, or hardlinks cannot write.

The sequence is implemented and measured for the restricted Linux managed
profile. [Qualification results and operational commands](MANAGED-WORKFLOW.md)
record the source-bound interruption and custody schedules, recovery checks,
resource measurements and remaining deployment limits.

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

Linked operation preservation is terminal: `preserve` retains the original
archive pins and uncertain entry dispositions, and blocks apply/resume/finish.
`abandon-before-effects` resolves a trusted process interruption before the
outcome journal was published. It is not repair for an externally deleted journal.
Preserved artifacts may contain later edits than the original archives; no
freed-space or complete capture claim follows from preservation.

### Bounded linked rescue verification

Each apply/resume execution verifies the complete pinned closure on entry
(pin-authority open and snapshot), then decodes the bounded archive manifests once. Each subsequent effect rechecks
exact active pin membership under the store lock and freshly verifies its affected
file blob. A restart gets fresh full verification. This avoids hashing the whole
archive for every leaf. It relies on the prototype's B-private immutable CAS and
pin-aware GC; membership alone is not blob-integrity evidence. Initial admission,
preservation and finalization still verify complete closure. Version 3 admits at most 2048 removal entries, with a separate 4 MiB full plan
and journal budget. Archive inventories remain bounded to 2048 entries, files to
16 MiB and each archive to 128 MiB. These are implementation admission limits;
larger-repository qualification requires fresh owned-fixture evidence. New version 3 operations publish each per-entry transition as a separately stamped record bounded to
4 KiB, bound to the exact immutable plan, operation, entry and pin generation.
Inspection reconstructs acknowledged progress; missing progress never proves
removal. Initial and terminal transitions still publish the complete bounded
operation record, including all outcomes required by the independent pin-release
verifier. Legacy version 2 operations continue to publish full journals; old readers refuse
version 3. Legacy v2 retains its 256-entry and 1 MiB journal bounds.
