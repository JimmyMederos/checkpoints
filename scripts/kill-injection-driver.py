#!/usr/bin/env python3
"""Owned strace controller. No ptrace FFI, injected errors, or product seams.

Every candidate syscall receives SIGSTOP. strace prints its completed result
and then the group-stop acknowledgement; only then do we resume or kill it.
Consequently positions denote *after* calls, including the last mutation.
Read-only open/openat calls are resumed but still increment syscall ordinals.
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
QUOTED = re.compile(r'"(?:[^"\\]|\\.)*"')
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
                       lambda m: m[1] + "-<pid>-" + self.token("temporary", m[3]) + ".tmp", value)
        value = re.sub(r"(?:pipe|socket):\[\d+\]", "<ipc>", value)
        return value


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
    failure = re.match(r"-\d+\s+([A-Z][A-Z0-9_]+)", outcome)
    result = "result=" + (failure[1] if failure else "ok")
    return normalizer.normalize(name + " " + " ".join(paths + flags + [result]))


def mutating(name, body):
    return name in CANDIDATES and (name not in {"open", "openat", "openat2"}
                                   or WRITABLE.search(body) is not None)


class Controller:
    def __init__(self, process, root, target, artifacts):
        self.process = process
        self.root = root
        self.normalizer = Normalizer(root, artifacts)
        self.target = target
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
        self.deferred = collections.defaultdict(list)
        self.ordinals = collections.Counter()
        self.mutations = collections.Counter()
        self.pending_stop = {}
        self.positions = []
        self.prefixes = collections.defaultdict(list)
        self.killed = None

    def identify(self, pid, parent_hint=None, key_hint=None):
        if pid in self.identities:
            return self.identities[pid]
        try:
            info = proc_info(pid)
        except FileNotFoundError:
            if key_hint is not None and parent_hint in self.identities:
                # An owned, traced clone may finish without making any
                # candidate call. Its birth remains valid after it exits.
                self.identities[pid] = key_hint
                self.leaders[pid] = (self.leaders[parent_hint]
                                     if self.birth_is_thread.get(parent_hint) else pid)
                return key_hint
            if self.identities:
                raise PendingBirth()
            raise
        if info["tracer"] != self.process.pid or info["session"] != self.process.pid:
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
                    except FileNotFoundError:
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
        self.descriptors[pid] = os.pidfd_open(info["tgid"])
        return key

    def send(self, pid, sig):
        if pid in self.identities and pid not in self.descriptors:
            info = proc_info(pid)
            if info["tracer"] != self.process.pid or info["session"] != self.process.pid:
                raise Failure(f"refusing unowned signal target {pid}")
            self.descriptors[pid] = os.pidfd_open(info["tgid"])
        if pid not in self.descriptors:
            raise Failure(f"refusing signal to unknown process {pid}")
        # pidfds cannot race PID reuse, even when a parent reaps a killed child.
        signal.pidfd_send_signal(self.descriptors[pid], sig)

    def consume(self, line):
        matched = LINE.match(line)
        if not matched:
            raise Failure(f"unparseable strace line: {line}")
        pid, body = int(matched[1]), matched[2]
        if body.startswith("+++"):
            leader = self.leaders.get(pid)
            if leader in self.group_stops:
                acknowledgements = self.group_stops[leader]
                if acknowledgements:
                    self.stopped(next(iter(acknowledgements)))
            return
        try:
            self.identify(pid)
        except PendingBirth:
            self.deferred[pid].append(line)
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
                for deferred in self.deferred.pop(int(child[1]), []):
                    self.consume(deferred)
        if name not in CANDIDATES:
            return
        self.ordinals[pid, name] += 1
        self.pending_stop[pid] = (name, body)

    def stopped(self, pid):
        leader = self.leaders[pid]
        stopped = self.group_stops[leader]
        stopped.add(pid)
        # SIGSTOP is a thread-group stop. Every sibling must acknowledge it
        # before any SIGCONT; otherwise one resumed thread can run beyond a
        # candidate while another sibling's old stop is still being decoded.
        live = set()
        for entry in Path(f"/proc/{leader}/task").iterdir():
            try:
                status = (entry / "status").read_text()
            except FileNotFoundError:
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
        self.send(pid, signal.SIGCONT)

    def completed_stop(self, pid):
        pending = self.pending_stop.pop(pid, None)
        if pending is None:
            return
        name, body = pending
        if not mutating(name, body):
            return
        self.mutations[pid] += 1
        key = self.identities[pid]
        position = {
            "process": key, "syscall": name, "ordinal": self.ordinals[pid, name],
            "mutation": self.mutations[pid], "detail": body, "pid": pid,
            "fingerprint": fingerprint(name, body, self.normalizer),
        }
        self.prefixes[key].append({k: position[k] for k in
                                   ("syscall", "ordinal", "mutation", "fingerprint")})
        self.positions.append(position)
        if self.target and self.killed is None and self.history:
            expected = self.history.get((key, position["mutation"]))
            if expected is None or any(position[k] != expected[k] for k in
                                       ("syscall", "ordinal", "mutation", "fingerprint")):
                raise Failure("non-deterministic syscall prefix: expected "
                              + json.dumps(expected) + ", observed " + json.dumps(position))
        if self.target and self.killed is None and key == self.target["process"]:
            index = position["mutation"] - 1
            expected_prefix = self.target["prefix"]
            if index < len(expected_prefix) and self.prefixes[key][index] != expected_prefix[index]:
                raise Failure("non-deterministic syscall prefix: expected "
                              + json.dumps(expected_prefix[index]) + ", observed "
                              + json.dumps(self.prefixes[key][index]) + f" at {key}")
            if position["mutation"] == self.target["mutation"]:
                if any(position[k] != self.target[k] for k in
                       ("syscall", "ordinal", "mutation", "fingerprint")):
                    raise Failure("target position did not match counting run")
                self.killed = position
                if self.target["mode"] == "tree":
                    # Kill the owned tracer/root group. --kill-on-exit sets
                    # PTRACE_O_EXITKILL for *every* tracee, so the kernel also
                    # kills Git children that created separate process groups.
                    os.killpg(self.process.pid, signal.SIGKILL)
                else:
                    self.send(pid, signal.SIGKILL)
                return

    def close(self):
        for fd in self.descriptors.values():
            os.close(fd)


def run(args):
    directory = Path(args.artifacts)
    directory.mkdir(parents=True, exist_ok=True)
    target = json.loads(Path(args.target).read_text()) if args.target else None
    read_fd, write_fd = os.pipe()
    # Observe every syscall so a new asynchronous/filesystem mutation route
    # cannot disappear behind the candidate filter.
    trace_set = "all"
    command = ["strace", "-f", "--always-show-pid", "--kill-on-exit", "-yy", "-s", "4096",
               "-o", f"/proc/self/fd/{write_fd}", "-e", f"trace={trace_set}",
               "-e", "inject=" + ",".join(CANDIDATES) + ":signal=SIGSTOP", "--"]
    started = time.monotonic()
    controller = None
    process = None
    try:
        with (directory / "stdout").open("wb") as stdout, \
                (directory / "stderr").open("wb") as stderr, \
                (directory / "strace").open("wb") as trace:
            process = subprocess.Popen(command + args.command, stdout=stdout, stderr=stderr,
                                       pass_fds=(write_fd,), start_new_session=True)
            os.close(write_fd)
            write_fd = None
            controller = Controller(process, args.root, target, directory)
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
                        controller.consume(line.decode("utf-8", errors="replace"))
            selector.close()
            if buffered and not (controller.killed and target["mode"] == "tree"):
                raise Failure("truncated final strace line")
            code = process.wait(timeout=2)
            if controller.deferred and not controller.killed:
                raise Failure("trace ended with unresolved process births: "
                              + str(sorted(controller.deferred)))
            if not controller.positions:
                detail = (directory / "stderr").read_text(errors="replace")
                if any(word in detail for word in ("Operation not permitted", "Permission denied", "ptrace")):
                    return {"skip": "ptrace unavailable: " + detail}
                raise Failure("no mutating calls traced: " + detail)
            if target and controller.killed is None:
                raise Failure("target counted position was never reached: " + json.dumps(target))
            return {"positions": controller.positions, "killed": controller.killed,
                    "code": code, "elapsed_ms": round((time.monotonic() - started) * 1000),
                    "stdout": (directory / "stdout").read_text(errors="replace"),
                    "stderr": (directory / "stderr").read_text(errors="replace")}
    finally:
        if process is not None and process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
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
        result = {"error": str(error)}
    Path(args.artifacts, "result.json").write_text(json.dumps(result))
    return 1 if "error" in result else 0


if __name__ == "__main__":
    sys.exit(main())
