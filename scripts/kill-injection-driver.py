#!/usr/bin/env python3
"""Owned strace controller. No ptrace FFI, injected errors, or product seams.

Counting is plain strace. Replay injects SIGSTOP at the selected syscall's
native ordinal in each tracee; only the selected stable lineage is killed,
and other tracees continue. strace prints the completed result and then the
group-stop acknowledgement. Positions are *after* calls, including the last
mutation. Read-only open/openat still increment native syscall ordinals.
The traced command uses one allowed CPU, recorded in every position and
reused on replay; the controller and fixture setup retain their affinity.
"""

import argparse
import collections
import json
import os
from pathlib import Path
import re
import selectors
import signal
import subprocess
import sys
import time
import traceback


# Include the requested minimum and older/alternate forms used by libc/git.
CANDIDATES = (
    "open,openat,openat2,creat,write,writev,pwrite64,pwritev,pwritev2,"
    "rename,renameat,renameat2,link,linkat,unlink,unlinkat,mkdir,mkdirat,rmdir,"
    "symlink,symlinkat,fsync,fdatasync,truncate,ftruncate,chmod,fchmod,fchmodat,"
    "fchmodat2,chown,fchown,lchown,fchownat,utime,utimes,futimesat,utimensat,"
    "mknod,mknodat,setxattr,lsetxattr,fsetxattr,removexattr,lremovexattr,"
    "fremovexattr,copy_file_range,sendfile,splice,tee,vmsplice,fallocate,msync,"
    "sync,syncfs,sync_file_range"
).split(",")
SPAWNS = {"clone", "clone3", "fork", "vfork"}
LINE = re.compile(r"^(\d+)\s+(.*)$")
CALL = re.compile(r"^(\w+)\(")
RESUME = re.compile(r"^<\.\.\. (\w+) resumed>(.*)$")
ANON_RESUMED = re.compile(r"^<\.\.\. \?\?\? resumed>\)\s+=\s+\?$")
TERMINAL = re.compile(r"^\+\+\+ (?:exited with \d+|killed by SIG[A-Z0-9]+(?: \(core dumped\))?) \+\+\+$")
QUOTED = re.compile(r'"(?:[^"\\]|\\.)*"')
STAGED_SYNC = re.compile(r"^fsync\((\d+<[^>]*/\.ckpt-wsnew-[^/>]+/tree/[^>]+>)\s*\)")
WRITABLE = re.compile(r"\bO_(?:WRONLY|RDWR|CREAT|TRUNC|APPEND|TMPFILE)\b")


class Failure(Exception):
    pass


class PendingBirth(Exception):
    pass


def proc_info(pid):
    # comm may contain spaces and ')'; all following stat fields are numeric.
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    status = Path(f"/proc/{pid}/status").read_text()
    return {
        # State and tracer must come from one read. A tracee that exits
        # between the two files would otherwise pair a live state with the
        # tracer link its death cleared, and look like a foreign process.
        # The kernel reads the tracer before the state, so in this file a
        # link cleared by death always comes with Z or X.
        "state": re.search(r"^State:\s+(\w)", status, re.M)[1],
        "parent": int(fields[1]), "group": int(fields[2]), "session": int(fields[3]),
        "start": fields[19],
        "tgid": int(re.search(r"^Tgid:\s+(\d+)", status, re.M)[1]),
        "tracer": int(re.search(r"^TracerPid:\s+(\d+)", status, re.M)[1]),
    }


class Normalizer:
    def __init__(self, root, artifacts):
        self.root = root
        self.artifacts = str(Path(artifacts).resolve())
        self.tokens = {}
        self.counts = collections.Counter()
        self.process = "root"
        self.temporary = {}

    def token(self, kind, text):
        if (kind, text) not in self.tokens:
            self.counts[kind] += 1
            self.tokens[kind, text] = f"<{kind}:{self.counts[kind]}>"
        return self.tokens[kind, text]

    def normalize(self, value):
        for stream in ("stdout", "stderr"):
            value = value.replace(self.artifacts + "/" + stream, "<" + stream + ">")
        value = value.replace(self.root, "<world>")
        # These are the producer's documented filename grammars, not a
        # blanket replacement of hashes, numbers, or owner filenames. Keep
        # distinct generated names distinct with a consistent bijection.
        value = re.sub(r"\bws-[0-9a-f]{16}\b",
                       lambda m: "ws-" + self.token("workspace", m[0]), value)
        value = re.sub(r"(\.ckpt-(?:wsnew|restore)-ws-<workspace:\d+>-)([0-9a-f]{8,32})(?=[/\"<> -]|$)",
                       lambda m: m[1] + self.token("operation", m[2]), value)
        value = re.sub(r"([a-z][a-z0-9-]*)-([0-9a-f]+)-([0-9a-f]{16})\.tmp\b",
                       self.temporary_name, value)
        value = re.sub(r"(?:pipe|socket):\[\d+\]", "<ipc>", value)
        return value

    def temporary_name(self, match):
        # Temp creation on independent threads may interleave. Give each
        # producer/label its own counter, but retain the nonce's global
        # association when another thread later renames the same file.
        label, nonce = match[1], match[3]
        if nonce not in self.temporary:
            kind = f"temporary:{self.process}:{label}"
            self.temporary[nonce] = self.token(kind, nonce)
        return label + "-<pid>-" + self.temporary[nonce] + ".tmp"


def fingerprint(name, body, normalizer):
    arguments = body[body.index("(") + 1:]
    if name in {"write", "writev", "pwrite64", "pwritev", "pwritev2"}:
        # Buffer bytes contain fresh record nonces/times, not path identity.
        paths = re.findall(r"<([^>]*)>", arguments.split(",", 1)[0])
    else:
        paths = QUOTED.findall(arguments.split(" = ", 1)[0])
        # Include descriptor paths for fsync/ftruncate and directory fds.
        paths += re.findall(r"<([^>]*)>", arguments.split(" = ", 1)[0])
    flags = re.findall(r"\bO_[A-Z_]+\b", arguments) if name.startswith("open") else []
    outcome = body.rsplit(" = ", 1)[-1]
    failure = re.match(r"(?:-\d+\s+|\?\s+)([A-Z][A-Z0-9_]+)", outcome)
    result = "result=" + (failure[1] if failure else "ok")
    return normalizer.normalize(name + " " + " ".join(paths + flags + [result]))


def mutating(name, body):
    return name in CANDIDATES and (name not in {"open", "openat", "openat2"}
                                   or WRITABLE.search(body) is not None)


def paced_sync(body, before):
    """Whether `body` is a sync that `ws new` makes by the clock.

    It syncs one staged project file whenever 100 ms of writing have passed,
    so whether and where that call appears depends on the machine's speed. It
    changes no name and no byte: a kill after it leaves what a kill after the
    call before it leaves. It is neither a position nor counted in an ordinal.

    Only the writer of project files sets a file's time, and it does so right
    before this sync. `before` is the thread's last call among CANDIDATES. The
    syncs of what ckpt itself puts in the tree (its marker, `.git`) follow a
    write, and stay positions.
    """
    synced = STAGED_SYNC.match(body)
    return synced is not None and before.startswith(f"utimensat({synced[1]}, NULL, ")


class Controller:
    def __init__(self, process, root, target, artifacts, cpu):
        self.process = process
        self.root = root
        self.normalizer = Normalizer(root, artifacts)
        self.target = target
        self.cpu = cpu
        self.history = {(p["process"], p["mutation"]): p
                        for p in target.get("history", [])} if target else {}
        self.identities = {}
        self.descriptors = {}
        self.starts = {}
        self.leaders = {}
        self.group_stops = collections.defaultdict(set)
        self.births = collections.Counter()
        self.pending_birth = {}
        self.birth_is_thread = {}
        self.unfinished = {}
        self.last_candidate = {}
        self.ended = set()
        self.exiting_groups = set()
        self.pending_exit_unknown = {}
        self.exit_unknown_tails = []
        self.deferred = collections.defaultdict(list)
        self.replaying_pre_cut = False
        self.orphan_tails = {}
        self.ordinals = collections.Counter()
        self.mutations = collections.Counter()
        self.pending_stop = {}
        self.positions = []
        self.prefixes = collections.defaultdict(list)
        self.killed = None
        self.last_event = None

    @staticmethod
    def dead(fd):
        with selectors.DefaultSelector() as watcher:
            watcher.register(fd, selectors.EVENT_READ)
            return bool(watcher.select(timeout=0))

    def resume_orphan_tail(self, pid, body):
        """Drain an owned, single-threaded orphan only after the proven cut.

        A creator can exit during vfork, leaving no numeric clone return.
        This grants SIGCONT authority, never a guessed lineage or a hit.
        """
        if (not self.killed or self.target["mode"] != "caller"
                or not body.startswith("--- stopped by SIGSTOP ---")
                or self.replaying_pre_cut
                or any(pre_cut for _line, pre_cut in self.deferred.get(pid, []))):
            return False
        selected_leader = self.leaders[self.killed["pid"]]
        if not self.group_death_acknowledged(selected_leader):
            return False
        info = proc_info(pid)
        if (info["tgid"] != pid or pid == selected_leader
                or info["session"] != self.process.pid or info["tracer"] != self.process.pid):
            raise Failure(f"refusing unowned orphan stop {pid}")
        fd = self.owned_pidfd(pid)
        try:
            after = proc_info(pid)
            if (after["start"] != info["start"] or after["tgid"] != pid
                    or after["session"] != self.process.pid or after["tracer"] != self.process.pid):
                raise Failure(f"orphan identity changed before resume: {pid}")
            # Do not weaken the existing all-siblings stop barrier. Git's
            # orphaned exec is single-threaded; other shapes still refuse.
            if {int(p.name) for p in Path(f"/proc/{pid}/task").iterdir()} != {pid}:
                raise Failure(f"unresolved orphan stop has unacknowledged siblings: {pid}")
            signal.pidfd_send_signal(fd, signal.SIGCONT)
        except BaseException:
            os.close(fd)
            raise
        old = self.orphan_tails.get(pid)
        if old is not None:
            os.close(old["fd"])
        self.orphan_tails[pid] = {"fd": fd, "start": info["start"]}
        return True

    def replay_deferred(self, pid):
        for line, pre_cut in self.deferred.pop(pid, []):
            earlier = self.replaying_pre_cut
            self.replaying_pre_cut = earlier or pre_cut
            try:
                self.consume(line)
            finally:
                self.replaying_pre_cut = earlier

    def check_pending(self):
        if self.pending_exit_unknown:
            raise Failure("trace ended with unresolved exit-only anonymous tails: "
                          + str(sorted(self.pending_exit_unknown)))
        unresolved = [pid for pid, events in self.deferred.items()
                      if any(pre_cut for _line, pre_cut in events)
                      or pid not in self.orphan_tails
                      or not self.dead(self.orphan_tails[pid]["fd"])]
        if unresolved:
            raise Failure("trace ended with unresolved process births: " + str(sorted(unresolved)))
        for leader in list(self.group_stops):
            if not self.group_death_acknowledged(leader):
                raise Failure(f"trace ended with an unacknowledged stop: {leader}")
            self.retire_dead_stop(leader)
        for pid in self.pending_stop:
            leader = self.leaders[pid]
            if not self.group_death_acknowledged(leader):
                raise Failure(f"trace ended with a pending syscall stop: {pid}")

    def check_tracer(self, stderr):
        """A tracer that gave up or died took every tracee with it.

        Only a tree kill may do that. Otherwise strace reports the end of the
        first process, whether that one ran on or was the caller killed.
        """
        if self.killed and self.target["mode"] == "tree":
            return
        for line in stderr.splitlines():
            if line.startswith("strace: ptrace("):
                raise Failure("tracer failed: " + line)
        if not any(self.identities.get(pid) == "root" for pid in self.ended):
            raise Failure("tracer ended before the first process did")

    def owned_pidfd(self, leader):
        before = proc_info(leader)
        if (before["session"] != self.process.pid
                or (before["tracer"] != self.process.pid and before["state"] not in {"Z", "X"})):
            raise Failure(f"refusing unowned process identity {leader}")
        fd = os.pidfd_open(leader)
        try:
            after = proc_info(leader)
            if after["start"] != before["start"] or after["session"] != self.process.pid:
                raise Failure(f"process identity changed while acquiring pidfd {leader}")
        except BaseException:
            os.close(fd)
            raise
        return fd

    def identify(self, pid, parent_hint=None, key_hint=None):
        if pid in self.identities:
            return self.identities[pid]
        try:
            info = proc_info(pid)
        except (FileNotFoundError, ProcessLookupError):
            if key_hint is not None and parent_hint in self.identities:
                # An owned, traced clone may finish without making any
                # candidate call. Its birth remains valid after it exits.
                self.identities[pid] = key_hint
                self.leaders[pid] = (self.leaders[parent_hint]
                                     if self.birth_is_thread.get(parent_hint) else pid)
                return key_hint
            if self.identities:
                raise PendingBirth()
            # Plain counting can finish before the controller decodes its
            # first line. The first PID in a launched strace is the root.
            self.identities[pid] = "root"
            self.leaders[pid] = pid
            return "root"
        if info["session"] == self.process.pid and info["tracer"] == 0:
            # /proc/stat and /proc/status are not one atomic snapshot: a
            # retiring thread can still look stopped after its tracer link
            # was cleared. Only a precise parsed clone return supplies its
            # historical identity. This grants no pidfd or signal authority.
            if key_hint is not None and parent_hint in self.identities:
                self.identities[pid] = key_hint
                self.leaders[pid] = (self.leaders[parent_hint]
                                     if self.birth_is_thread.get(parent_hint) else pid)
                return key_hint
            if not self.identities and info["parent"] == self.process.pid:
                self.identities[pid] = "root"
                self.leaders[pid] = pid
                return "root"
            raise PendingBirth()
        if (info["session"] != self.process.pid
                or (info["tracer"] != self.process.pid and info["state"] not in {"Z", "X"})):
            raise Failure(f"refusing unowned tracee {pid}: {info}")
        if not self.identities:
            if info["parent"] != self.process.pid:
                raise Failure("first tracee is not strace's direct child")
            key = "root"
        elif key_hint is not None:
            key = key_hint
        else:
            parent = parent_hint or (info["tgid"] if info["tgid"] != pid else info["parent"])
            possible = []
            for task in self.pending_birth:
                if self.leaders[task] != parent:
                    continue
                if info["tgid"] != pid and self.birth_is_thread.get(task):
                    possible.append(task)
                elif info["tgid"] == pid:
                    children = Path(f"/proc/{parent}/task/{task}/children")
                    try:
                        if str(pid) in children.read_text().split():
                            possible.append(task)
                    except (FileNotFoundError, ProcessLookupError):
                        pass
            if len(possible) > 1:
                # Linux exposes a thread's group leader, not its creating
                # TID. Wait for the precise clone return instead of guessing.
                raise PendingBirth()
            if len(possible) == 1:
                parent = possible[0]
            if parent not in self.identities or parent not in self.pending_birth:
                raise PendingBirth()
            key = self.identities[parent] + "." + str(self.pending_birth[parent])
        if key in self.identities.values():
            raise Failure(f"duplicate process lineage {key}")
        self.identities[pid] = key
        self.starts[pid] = info["start"]
        self.leaders[pid] = info["tgid"]
        # Linux pidfds address thread-group leaders. A caller kill means the
        # process making the syscall dies, including its sibling threads.
        try:
            self.descriptors[pid] = self.owned_pidfd(info["tgid"])
        except (FileNotFoundError, ProcessLookupError):
            # It already exited; trace ancestry still supplies its identity.
            pass
        return key

    def send(self, pid, sig):
        if pid in self.identities and pid not in self.descriptors:
            info = proc_info(pid)
            if info["tracer"] != self.process.pid or info["session"] != self.process.pid:
                raise Failure(f"refusing unowned signal target {pid}")
            self.descriptors[pid] = self.owned_pidfd(info["tgid"])
        if pid not in self.descriptors:
            raise Failure(f"refusing signal to unknown process {pid}")
        if sig == signal.SIGKILL:
            self.wait_tracer_idle()
        # pidfds cannot race PID reuse, even when a parent reaps a killed child.
        signal.pidfd_send_signal(self.descriptors[pid], sig)

    def wait_tracer_idle(self, timeout=5):
        """Wait until strace has finished with the stop it just printed.

        strace prints a group stop first and calls PTRACE_LISTEN after. A
        tracee killed in between makes that call fail, strace gives up, and
        --kill-on-exit ends the processes a caller kill must leave running.
        strace does not sleep between the two, so once it sleeps (in wait4,
        or on a full trace pipe) the call is behind it.
        """
        deadline = time.monotonic() + timeout
        while (state := proc_info(self.process.pid)["state"]) != "S":
            if state in {"Z", "X"} or time.monotonic() >= deadline:
                raise Failure(f"tracer not waiting before the kill: state {state}")
            time.sleep(0.0002)

    def consume(self, line):
        self.last_event = line
        if self.killed and self.target["mode"] == "tree":
            return
        matched = LINE.match(line)
        if not matched:
            raise Failure(f"unparseable strace line: {line}")
        pid, body = int(matched[1]), matched[2]
        # Known tracees may have earlier deferred entries whose exit-tail
        # obligations must be established before this event, even a terminal.
        if pid in self.identities:
            self.replay_deferred(pid)
        if any(tail["tid"] == pid for tail in self.exit_unknown_tails):
            raise Failure(f"event after exit-only anonymous tail terminated: {line}")
        # strace can render a dying sibling as exactly this anonymous entry
        # after exit_group has begun. This exception grants no syscall or
        # mutation position: only a post-cut caller tail, with known group
        # teardown and the SAME TID's next event an explicit terminal line.
        # Neither `= ?`, a sibling's exit, nor a dead group substitutes for it.
        if pid in self.pending_exit_unknown:
            tail = self.pending_exit_unknown[pid]
            if ANON_RESUMED.fullmatch(body) and "resumed" not in tail:
                # strace may first close the anonymous entry with a result
                # that never arrived (`= ?`: the thread died inside the
                # call). Once only; it completes nothing, and the terminal
                # line is still required (hosted CI run 46112558936).
                tail["resumed"] = line
                return
            if not TERMINAL.fullmatch(body):
                raise Failure(f"exit-only anonymous tail followed by nonterminal event: {line}")
            tail = self.pending_exit_unknown.pop(pid)
            self.exit_unknown_tails.append({**tail, "terminal": line})
        if body.startswith("+++"):
            self.ended.add(pid)
            leader = self.leaders.get(pid)
            if leader in self.group_stops:
                acknowledgements = self.group_stops[leader]
                if acknowledgements:
                    self.stopped(next(iter(acknowledgements)))
            return
        try:
            self.identify(pid)
        except PendingBirth:
            if self.resume_orphan_tail(pid, body):
                return
            self.deferred[pid].append((line, self.killed is None or self.replaying_pre_cut))
            return
        # A formerly ambiguous birth may become identifiable before its
        # parent's clone-return line is decoded. Replay that tracee's older
        # entries before decoding its current resumed syscall.
        self.replay_deferred(pid)
        if any(tail["tid"] == pid for tail in self.exit_unknown_tails):
            raise Failure(f"event after exit-only anonymous tail terminated: {line}")
        if pid in self.pending_exit_unknown:
            raise Failure(f"exit-only anonymous tail followed by nonterminal event: {line}")
        if body == "???( <unfinished ...>":
            leader = self.leaders[pid]
            if (not self.killed or self.target["mode"] != "caller"
                    or self.replaying_pre_cut or leader not in self.exiting_groups
                    or pid in self.unfinished):
                raise Failure(f"anonymous syscall outside proven caller exit tail: {line}")
            self.pending_exit_unknown[pid] = {"tid": pid, "group": leader, "entry": line}
            return
        if body.startswith("--- stopped by SIGSTOP ---"):
            self.stopped(pid)
            return
        if body.startswith("---"):
            return
        resumed = RESUME.match(body)
        if resumed:
            prefix = self.unfinished.pop(pid, None)
            if prefix is None:
                raise Failure(f"resumed syscall without entry: {line}")
            body = prefix + resumed[2]
        call = CALL.match(body)
        if not call:
            raise Failure(f"unrecognized syscall line: {line}")
        name = call[1]
        if name == "exit_group":
            # A seccomp refusal can make even exit_group return. Such a
            # result is not teardown evidence, including a resumed return.
            if not (body.endswith("<unfinished ...>")
                    or re.search(r"\)\s+=\s+\?$", body)):
                raise Failure(f"exit_group returned without terminating: {line}")
            self.exiting_groups.add(self.leaders[pid])
        if name in {"io_uring_setup", "io_uring_enter", "io_submit", "mount", "mount_setattr",
                    "move_mount", "umount2", "pivot_root", "fsconfig", "fsmount", "quotactl"}:
            raise Failure(f"unsupported mutation mechanism observed: {body}")
        if name in {"mmap", "mmap2"} and "MAP_SHARED" in body and "PROT_WRITE" in body:
            raise Failure(f"shared writable mmap is outside syscall-position coverage: {body}")
        if name == "ioctl" and any(flag in body for flag in
                                  ("FICLONE", "FIDEDUPERANGE", "FS_IOC_SET", "FITRIM")):
            raise Failure(f"unsupported mutating ioctl observed: {body}")
        if name in SPAWNS and not resumed:
            self.births[pid] += 1
            self.pending_birth[pid] = self.births[pid]
            self.birth_is_thread[pid] = "CLONE_THREAD" in body
        if body.endswith("<unfinished ...>"):
            self.unfinished[pid] = body[:-len("<unfinished ...>")]
            return
        if name in SPAWNS:
            # A stop can interrupt clone before any child exists. The
            # kernel replays that same logical spawn after ERESTART*;
            # it must not acquire a second stable birth ordinal.
            if re.search(r"=\s+\?\s+ERESTART[A-Z_]+\b", body):
                self.births[pid] -= 1
            child = re.search(r"\)\s+=\s+(\d+)", body)
            if child and int(child[1]) > 0:
                child_pid = int(child[1])
                key = self.identities[pid] + "." + str(self.pending_birth[pid])
                if child_pid not in self.identities:
                    self.identify(child_pid, parent_hint=pid, key_hint=key)
                elif self.identities[child_pid] != key:
                    raise Failure("birth lineage changed after spawn resumed")
            self.pending_birth.pop(pid, None)
            self.birth_is_thread.pop(pid, None)
            if child:
                self.replay_deferred(int(child[1]))
        if name not in CANDIDATES:
            return
        before = self.last_candidate.get(pid, "")
        self.last_candidate[pid] = body
        if paced_sync(body, before):
            return
        self.ordinals[pid, name] += 1
        position = self.record(pid, name, body)
        if (self.target and name == self.target["syscall"]
                and self.ordinals[pid, name] == self.target["ordinal"]):
            self.pending_stop[pid] = (position, name, body)

    def group_death_acknowledged(self, leader, timeout=0):
        fd = next((fd for task, fd in self.descriptors.items()
                   if self.leaders[task] == leader), None)
        if fd is None:
            return False
        with selectors.DefaultSelector() as watcher:
            watcher.register(fd, selectors.EVENT_READ)
            return bool(watcher.select(timeout=timeout))

    def retire_dead_stop(self, leader):
        if not self.killed and self.target and any(
                identity == self.target["process"] and self.leaders[task] == leader
                for task, identity in self.identities.items()):
            raise Failure("selected process died before the requested target was killed")
        self.group_stops.pop(leader, None)
        for task in list(self.pending_stop):
            if self.leaders[task] == leader:
                self.pending_stop.pop(task)

    def stopped(self, pid):
        leader = self.leaders[pid]
        if self.group_death_acknowledged(leader):
            self.retire_dead_stop(leader)
            return
        stopped = self.group_stops[leader]
        stopped.add(pid)
        # SIGSTOP is a thread-group stop. Every sibling must acknowledge it
        # before any SIGCONT; otherwise one resumed thread can run beyond a
        # candidate while another sibling's old stop is still being decoded.
        live = set()
        try:
            entries = list(Path(f"/proc/{leader}/task").iterdir())
        except (FileNotFoundError, ProcessLookupError) as error:
            if self.group_death_acknowledged(leader, timeout=1):
                self.retire_dead_stop(leader)
                return
            raise Failure(f"task directory vanished without original pidfd death acknowledgement: {leader}") from error
        for entry in entries:
            try:
                status = (entry / "status").read_text()
            except (FileNotFoundError, ProcessLookupError):
                continue
            state = re.search(r"^State:\s+(\w)", status, re.M)[1]
            if state not in {"Z", "X"}:
                live.add(int(entry.name))
        if not live.issubset(stopped):
            return
        self.group_stops.pop(leader, None)
        for member in list(self.pending_stop):
            if self.leaders[member] == leader:
                self.completed_stop(member)
                if self.killed and (self.target["mode"] == "tree"
                                    or self.leaders[self.killed["pid"]] == leader):
                    return
        try:
            self.send(pid, signal.SIGCONT)
        except ProcessLookupError as error:
            if self.group_death_acknowledged(leader, timeout=1):
                self.retire_dead_stop(leader)
                return
            raise Failure(f"resume lost process without original pidfd death acknowledgement: {leader}") from error

    def completed_stop(self, pid):
        pending = self.pending_stop.pop(pid, None)
        if pending is None:
            return
        position, name, body = pending
        if self.identities[pid] != self.target["process"] or self.killed is not None:
            return
        if position is None:
            raise Failure(f"target native ordinal reached a read-only call: {body}")
        if any(position[k] != self.target[k] for k in
               ("syscall", "ordinal", "mutation", "fingerprint")):
            raise Failure("target position did not match counting run")
        if self.target["mode"] == "tree":
            # --kill-on-exit sets PTRACE_O_EXITKILL for *every* tracee,
            # including Git children with separate process groups.
            os.killpg(self.process.pid, signal.SIGKILL)
        else:
            self.send(pid, signal.SIGKILL)
        self.killed = position

    def record(self, pid, name, body):
        if not mutating(name, body):
            return None
        self.mutations[pid] += 1
        key = self.identities[pid]
        self.normalizer.process = key
        position = {
            "process": key, "syscall": name, "ordinal": self.ordinals[pid, name],
            "mutation": self.mutations[pid], "detail": body, "pid": pid,
            "cpu": self.cpu,
            "fingerprint": fingerprint(name, body, self.normalizer),
        }
        self.prefixes[key].append({k: position[k] for k in
                                   ("syscall", "ordinal", "mutation", "fingerprint")})
        self.positions.append(position)
        if self.target and (self.killed is None or self.replaying_pre_cut) and self.history:
            expected = self.history.get((key, position["mutation"]))
            if expected is None or any(position[k] != expected[k] for k in
                                       ("syscall", "ordinal", "mutation", "fingerprint")):
                raise Failure("non-deterministic syscall prefix: expected "
                              + json.dumps(expected) + ", observed " + json.dumps(position))
        if self.target and (self.killed is None or self.replaying_pre_cut) and key == self.target["process"]:
            index = position["mutation"] - 1
            expected_prefix = self.target["prefix"]
            if index < len(expected_prefix) and self.prefixes[key][index] != expected_prefix[index]:
                raise Failure("non-deterministic syscall prefix: expected "
                              + json.dumps(expected_prefix[index]) + ", observed "
                              + json.dumps(self.prefixes[key][index]) + f" at {key}")
        return position

    def close(self):
        for fd in self.descriptors.values():
            os.close(fd)
        for tail in self.orphan_tails.values():
            os.close(tail["fd"])

    def wait_deaths(self, timeout=10):
        """Wait for actual process death, including separate-PGID Git.

        Tracer EOF alone is insufficient: its file descriptors can close
        before EXITKILL tracees finish exiting. pidfds give the kernel's
        death acknowledgement. A private-session scan catches a newborn
        descendant whose clone line was still buffered at the selected cut.
        """
        deadline = time.monotonic() + timeout
        selector = selectors.DefaultSelector()
        extra = []
        try:
            for fd in self.descriptors.values():
                selector.register(fd, selectors.EVENT_READ)
            for tail in self.orphan_tails.values():
                selector.register(tail["fd"], selectors.EVENT_READ)
            while True:
                while selector.get_map():
                    if time.monotonic() >= deadline:
                        raise Failure("owned tracees did not die before recovery deadline")
                    for key, _events in selector.select(timeout=0.1):
                        selector.unregister(key.fd)
                if not self.killed or self.target["mode"] != "tree":
                    break
                for entry in Path("/proc").iterdir():
                    if not entry.name.isdigit():
                        continue
                    try:
                        info = proc_info(int(entry.name))
                        state = (entry / "stat").read_text().rsplit(")", 1)[1].split()[0]
                    except (FileNotFoundError, ProcessLookupError):
                        continue
                    if info["session"] != self.process.pid or state in {"Z", "X"}:
                        continue
                    try:
                        fd = os.pidfd_open(int(entry.name))
                    except ProcessLookupError:
                        continue
                    extra.append(fd)
                    selector.register(fd, selectors.EVENT_READ)
                if not selector.get_map():
                    break
        finally:
            selector.close()
            for fd in extra:
                os.close(fd)


def run(args):
    directory = Path(args.artifacts)
    directory.mkdir(parents=True, exist_ok=True)
    target = json.loads(Path(args.target).read_text()) if args.target else None
    allowed = sorted(os.sched_getaffinity(0))
    cpu = target.get("cpu", allowed[0]) if target else allowed[0]
    if cpu not in allowed:
        raise Failure(f"counting-run CPU {cpu} is no longer allowed: {allowed}")
    read_fd, write_fd = os.pipe()
    # Observe every syscall so a new asynchronous/filesystem mutation route
    # cannot disappear behind the candidate filter.
    trace_set = "all"
    command = ["strace", "-f", "--always-show-pid", "--kill-on-exit", "-yy", "-s", "4096",
               "-o", f"/proc/self/fd/{write_fd}", "-e", f"trace={trace_set}"]
    if target:
        ordinal = target["ordinal"]
        if not 1 <= ordinal <= 65535:
            raise Failure(f"target ordinal outside strace when= range: {ordinal}")
        # Paced syncs before the target raise its native ordinal: stop at
        # every fsync from there on, and resume those that are not the target.
        onwards = "+" if target["syscall"] == "fsync" else ""
        command += ["-e", f"inject={target['syscall']}:signal=SIGSTOP:when={ordinal}{onwards}"]
    command += ["--"]
    started = time.monotonic()
    controller = None
    process = None
    phase = "launch tracer"
    try:
        with (directory / "stdout").open("wb") as stdout, \
                (directory / "stderr").open("wb") as stderr, \
                (directory / "strace").open("wb") as trace:
            process = subprocess.Popen(command + args.command, stdout=stdout, stderr=stderr,
                                       pass_fds=(write_fd,), start_new_session=True,
                                       # This controller is single-threaded.
                                       preexec_fn=lambda: os.sched_setaffinity(0, {cpu}))
            os.close(write_fd)
            write_fd = None
            controller = Controller(process, args.root, target, directory, cpu)
            selector = selectors.DefaultSelector()
            selector.register(read_fd, selectors.EVENT_READ)
            buffered = b""
            eof = False
            while not eof:
                if time.monotonic() - started > args.timeout:
                    raise Failure("traced command exceeded timeout")
                for _key, _events in selector.select(timeout=0.2):
                    chunk = os.read(read_fd, 65536)
                    if not chunk:
                        eof = True
                        break
                    trace.write(chunk)
                    trace.flush()
                    buffered += chunk
                    while b"\n" in buffered:
                        line, buffered = buffered.split(b"\n", 1)
                        phase = "consume trace event"
                        controller.consume(line.decode("utf-8", errors="replace"))
            selector.close()
            if buffered and not (controller.killed and target["mode"] == "tree"):
                raise Failure("truncated final strace line")
            phase = "wait tracer exit"
            code = process.wait(timeout=2)
            phase = "wait owned process death"
            controller.wait_deaths()
            controller.check_pending()
            if not controller.positions:
                detail = (directory / "stderr").read_text(errors="replace")
                if any(word in detail for word in ("Operation not permitted", "Permission denied", "ptrace")):
                    return {"skip": "ptrace unavailable: " + detail}
                raise Failure("no mutating calls traced: " + detail)
            controller.check_tracer((directory / "stderr").read_text(errors="replace"))
            if target and controller.killed is None:
                raise Failure("target counted position was never reached: " + json.dumps(target))
            return {"positions": controller.positions, "killed": controller.killed,
                    "exit_unknown_tails": controller.exit_unknown_tails,
                    "orphan_tails_resumed": [{"pid": pid, "start": tail["start"]}
                                             for pid, tail in controller.orphan_tails.items()],
                    "affinity": [cpu],
                    "code": code, "elapsed_ms": round((time.monotonic() - started) * 1000),
                    "stdout": (directory / "stdout").read_text(errors="replace"),
                    "stderr": (directory / "stderr").read_text(errors="replace")}
    except (Failure, OSError, subprocess.SubprocessError) as error:
        error.kill_injection_context = {"phase": phase,
            "last_event": controller.last_event if controller else None,
            "killed": controller.killed if controller else None}
        raise
    finally:
        if process is not None and process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            if controller is not None:
                controller.wait_deaths()
        if controller is not None:
            controller.close()
        os.close(read_fd)
        if write_fd is not None:
            os.close(write_fd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--artifacts", required=True)
    parser.add_argument("--root", required=True)
    parser.add_argument("--target")
    parser.add_argument("--timeout", type=float, default=90)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.command and args.command[0] == "--":
        args.command.pop(0)
    try:
        result = run(args)
    except (Failure, OSError, subprocess.SubprocessError) as error:
        result = {"error": str(error), "traceback": traceback.format_exc(),
                  "context": getattr(error, "kill_injection_context", {})}
    Path(args.artifacts, "result.json").write_text(json.dumps(result))
    return 1 if "error" in result else 0


if __name__ == "__main__":
    sys.exit(main())
