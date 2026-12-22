#!/usr/bin/env python3
"""Direct mechanical checks, independent of ckpt and its recovery oracle.

Run with python3 scripts/kill-injection-selftest.py [artifact-directory].
The optional directory retains evidence; otherwise owned temporary files
are removed. No dependencies beyond Linux, strace, and Python's stdlib.
"""

import importlib.util
import json
import os
import signal
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest import mock


HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("driver", HERE / "kill-injection-driver.py")
driver = importlib.util.module_from_spec(spec)
spec.loader.exec_module(driver)


PROGRAM = r"""
import os, sys
root = sys.argv[1]
os.mkdir(root + '/made')
fd = os.open(root + '/readme', os.O_RDONLY)
os.close(fd)
fd = os.open(root + '/output', os.O_WRONLY | os.O_CREAT, 0o600)
os.write(fd, b'root-before')
os.close(fd)
pid = os.fork()
if pid == 0:
    os.setpgrp()  # ckpt gives its Git children independent process groups.
    fd = os.open(root + '/child', os.O_WRONLY | os.O_CREAT, 0o600)
    os.write(fd, b'child-first')
    os.write(fd, b'child-final')
    os.close(fd)
    os._exit(0)
os.waitpid(pid, 0)
fd = os.open(root + '/root-done', os.O_WRONLY | os.O_CREAT, 0o600)
os.write(fd, b'root-final')
os.close(fd)
"""


def invoke(directory, name, target=None, program=PROGRAM, controller=None):
    world = directory / (name + "-world")
    world.mkdir()
    (world / "readme").write_text("fixture")
    artifacts = directory / name
    command = [sys.executable, *(controller or [str(HERE / "kill-injection-driver.py")]),
               "--root", str(world), "--artifacts", str(artifacts), "--timeout", "10"]
    if target is not None:
        target_file = directory / (name + "-target.json")
        target_file.write_text(json.dumps(target))
        command += ["--target", str(target_file)]
    command += ["--", sys.executable, "-S", "-c", program, str(world)]
    output = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                            timeout=20, check=False)
    result = json.loads((artifacts / "result.json").read_text())
    if "error" in result:
        raise AssertionError(result["error"] + "; " + output.stderr.decode())
    if "skip" in result:
        raise AssertionError(result["skip"])
    assert output.returncode == 0, output.stderr
    return result, world


def request(position, baseline, mode):
    target = dict(position, mode=mode)
    target["prefix"] = [
        {k: p[k] for k in ("syscall", "ordinal", "mutation", "fingerprint")}
        for p in baseline if p["process"] == position["process"]
        and p["mutation"] <= position["mutation"]
    ]
    target["history"] = [{k: p[k] for k in
                          ("process", "syscall", "ordinal", "mutation", "fingerprint")}
                         for p in baseline]
    return target


def key(position):
    return position["process"], position["syscall"], position["ordinal"]


def when_semantics(directory):
    # Ignore injected SIGUSR1 so all observations can finish. The child is
    # born after the parent's second write/mkdir: its counters must restart.
    program = r"""
import os, signal, sys
signal.signal(signal.SIGUSR1, signal.SIG_IGN)
root = sys.argv[1]
os.write(1, b'one\n'); os.write(1, b'two\n')
os.mkdir(root + '/p1'); os.mkdir(root + '/p2')
pid = os.fork()
if pid == 0:
    os.write(1, b'child-one\n'); os.write(1, b'child-two\n')
    os.mkdir(root + '/c1'); os.mkdir(root + '/c2')
    os._exit(0)
os.waitpid(pid, 0)
"""
    world = directory / "when-world"
    world.mkdir()
    trace = directory / "when-strace"
    result = subprocess.run([
        "strace", "-f", "--always-show-pid", "-o", str(trace),
        "-e", "trace=write,mkdir", "-e", "inject=write,mkdir:signal=SIGUSR1:when=2",
        sys.executable, "-S", "-c", program, str(world)
    ], stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=20, check=False)
    assert result.returncode == 0, result.stderr
    seen = {}
    signals = []
    for line in trace.read_text().splitlines():
        match = driver.LINE.match(line)
        assert match, line
        pid, body = int(match[1]), match[2]
        call = driver.CALL.match(body)
        if call:
            name = call[1]
            seen[pid, name] = seen.get((pid, name), 0) + 1
        if "--- SIGUSR1" in body:
            signals.append((pid, dict(seen)))
    assert len(signals) == 4, signals
    pids = {pid for pid, _ in signals}
    assert len(pids) == 2, signals
    for pid in pids:
        observations = [snapshot for process, snapshot in signals if process == pid]
        assert len(observations) == 2
        assert observations[0][pid, "write"] == 2
        assert observations[1][pid, "mkdir"] == 2
    return "when=2 injected the second write and second mkdir in each of two tracees"


def late_stop_regression():
    class FakeProcess:
        pid = 700001
    # An original owned pidfd is the only authority to retire a vanished
    # group's notifications. A directory miss alone proves nothing.
    child = subprocess.Popen([sys.executable, "-S", "-c", "import time; time.sleep(10)"])
    fd = os.pidfd_open(child.pid)
    try:
        fake = child.pid + 1_000_000_000
        live = driver.Controller(FakeProcess(), "/world", None, "/artifacts", 0)
        live.identities[fake] = "root.other"
        live.leaders[fake] = fake
        live.descriptors[fake] = fd
        try:
            live.stopped(fake)
        except driver.Failure as error:
            assert "without original pidfd death acknowledgement" in str(error)
        else:
            raise AssertionError("bare missing task directory retired a live process")
        signal.pidfd_send_signal(fd, signal.SIGKILL)
        child.wait(timeout=2)
        selected = {"process": "root.child", "pid": child.pid, "syscall": "write",
                    "ordinal": 1, "mutation": 1, "fingerprint": "write <ipc> result=ok", "mode": "caller"}
        late = driver.Controller(FakeProcess(), "/world", selected, "/artifacts", 0)
        late.identities[child.pid] = "root.child"
        late.leaders[child.pid] = child.pid
        late.descriptors[child.pid] = fd
        late.killed = selected
        late.group_stops[child.pid].add(child.pid)
        late.pending_stop[child.pid] = (selected, "write", "write(1, \"x\", 1) = 1")
        late.consume(f"{child.pid} +++ killed by SIGKILL +++")
        assert late.killed is selected and not late.group_stops and not late.pending_stop
        late.killed = None
        late.pending_stop[child.pid] = (selected, "write", "write(1, \"x\", 1) = 1")
        try:
            late.stopped(child.pid)
        except driver.Failure as error:
            assert "selected process died before" in str(error)
        else:
            raise AssertionError("dead selected process became a synthetic hit")
        assert late.killed is None
        def failed_signal(*_args):
            raise ProcessLookupError("selected process vanished before signal delivery")
        late.send = failed_signal
        try:
            late.completed_stop(child.pid)
        except ProcessLookupError:
            pass
        else:
            raise AssertionError("failed SIGKILL was accepted")
        assert late.killed is None
    finally:
        if child.poll() is None:
            signal.pidfd_send_signal(fd, signal.SIGKILL)
            child.wait(timeout=2)
        os.close(fd)


def exiting_leader_snapshot():
    """A leader that dies while it is being read is still the controller's."""
    class FakeProcess:
        pid = 700001
    # Fields after comm: state, parent, group, session, ..., start time.
    stat = "700002 (git) {} 700001 700002 {} " + "0 " * 15 + "1234 0"
    status = "Name:\tgit\nState:\t{} (x)\nTgid:\t700002\nTracerPid:\t{}\n"

    def acquire(first_state, state, tracer, session=700001):
        def read_text(path, *_args, **_kwargs):
            return (stat.format(first_state, session) if path.name == "stat"
                    else status.format(state, tracer))
        controller = driver.Controller(FakeProcess(), "/world", None, "/artifacts", 0)
        with mock.patch.object(driver.Path, "read_text", read_text), \
                mock.patch.object(driver.os, "pidfd_open", return_value=-1), \
                mock.patch.object(driver.os, "close"):
            return controller.owned_pidfd(700002)

    # Alive in stat, dead and released by its tracer in status.
    assert acquire("t", "Z", 0) == -1
    assert acquire("R", "Z", 700050) == -1
    for unowned in (("t", "R", 0), ("Z", "R", 0), ("t", "t", 700099),
                    ("t", "Z", 0, 700077), ("t", "t", 700001, 700077)):
        try:
            acquire(*unowned)
        except driver.Failure as error:
            assert "refusing unowned process identity" in str(error)
        else:
            raise AssertionError(f"unowned process accepted: {unowned}")


# With argv[2], a paced sync that the counting run does not have.
PACED = r"""
import os, sys
stage = sys.argv[1] + '/.ckpt-wsnew-ws-0123456789abcdef-34e7f360'
os.makedirs(stage + '/tree')
def put(path, sync, timed=False):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT, 0o600)
    os.write(fd, b'x')
    if timed: os.utime(fd, (1, 1))
    if sync: os.fsync(fd)
    os.close(fd)
put(stage + '/tree/a', PACE, timed=True)
put(stage + '/tree/b', False, timed=True)
put(stage + '/tree/write-1a2b-0123456789abcdef.tmp', True)
put(stage + '/tree/.git', True)
put(stage + '/index', True)
"""


def paced_sync_is_no_position(directory):
    counted, _ = invoke(directory, "paced-count", program=PACED.replace("PACE", "False"))
    positions = counted["positions"]
    synced = [p for p in positions if p["syscall"] == "fsync"]
    assert [p["ordinal"] for p in synced] == [1, 2, 3], synced
    assert [p["fingerprint"].split("/")[-1].split(" ")[0] for p in synced] == \
        ["write-<pid>-<temporary:root:write:1>.tmp", ".git", "index"], synced
    again, _ = invoke(directory, "paced-count-again", program=PACED.replace("PACE", "True"))
    assert [p["fingerprint"] for p in again["positions"]] == [p["fingerprint"] for p in positions]
    for pace in ("False", "True"):
        for index, position in enumerate(positions):
            result, world = invoke(directory, f"paced-{pace}-{index}",
                                   request(position, positions, "caller"),
                                   PACED.replace("PACE", pace))
            assert key(result["killed"]) == key(position), (pace, position)
            tree = world / ".ckpt-wsnew-ws-0123456789abcdef-34e7f360/tree"
            if key(position) == ("root", "fsync", 1):
                assert len(list(tree.glob("write-*"))) == 1 and not (tree / ".git").exists()
    staged = "19</w/.ckpt-wsnew-ws-1-2/tree/a>"
    timed = f"utimensat({staged}, NULL, [UTIME_OMIT, {{tv_sec=1, tv_nsec=0}}], 0) = 0"
    assert driver.paced_sync(f"fsync({staged} ) = 0", timed)
    elsewhere = "19</w/tree/a>"
    for body, before in ((f"fsync({staged}) = 0", f'write({staged}, "x", 1) = 1'),
                         (f"fsync({staged}) = 0", ""),
                         (f"fsync({staged}) = 0", timed.replace("tree/a>", "tree/b>")),
                         (f"fsync({elsewhere}) = 0", timed.replace(staged, elsewhere)),
                         (f"fdatasync({staged}) = 0", timed)):
        assert not driver.paced_sync(body, before), (body, before)


# The controller with a tracer that dies right after a caller kill.
TRACER_DIES = r"""
import importlib.util, os, signal, sys, time
spec = importlib.util.spec_from_file_location('controller', sys.argv.pop(1))
d = importlib.util.module_from_spec(spec); spec.loader.exec_module(d)
consume = d.Controller.consume
def dying(self, line):
    # The survivor then computes and calls nothing: strace sits in wait4 and
    # the last line it wrote is whole.
    consume(self, line)
    if self.killed and " getppid()" in line:
        time.sleep(0.05)
        self.wait_tracer_idle()
        os.kill(self.process.pid, signal.SIGKILL)
d.Controller.consume = dying
sys.exit(d.main())
"""

# A child writes and is killed; the first process goes on for a while.
SURVIVOR = r"""
import os
pid = os.fork()
if pid == 0:
    os.write(1, b'child')
    os._exit(0)
os.waitpid(pid, 0)
os.getppid()
for _ in range(20_000_000): pass
os.write(1, b'survivor')
"""


def dead_tracer_is_a_failure(directory):
    counted, _ = invoke(directory, "tracer-count", program=SURVIVOR)
    position = next(p for p in counted["positions"] if p["process"] != "root")
    target = request(position, counted["positions"], "caller")
    result, _ = invoke(directory, "tracer-lives", target, SURVIVOR)
    assert result["stdout"] == "childsurvivor", result
    wrapper = directory / "tracer-dies.py"
    wrapper.write_text(TRACER_DIES)
    try:
        invoke(directory, "tracer-dies", target, SURVIVOR,
               controller=[str(wrapper), str(HERE / "kill-injection-driver.py")])
    except AssertionError as error:
        assert "tracer ended before the first process did" in str(error), error
    else:
        raise AssertionError("a caller kill that ended every process was accepted")
    class FakeProcess:
        pid = 700001
    gave_up = driver.Controller(FakeProcess(), "/world", None, "/artifacts", 0)
    gave_up.identities[700002] = "root"
    gave_up.ended.add(700002)
    gave_up.check_tracer("strace: something else\n")
    try:
        gave_up.check_tracer("strace: ptrace(PTRACE_SYSCALL,pid:1,sig:0): Input/output error\n")
    except driver.Failure as error:
        assert "tracer failed" in str(error)
    else:
        raise AssertionError("a tracer that gave up was accepted")


def main(directory):
    directory.mkdir(parents=True, exist_ok=True)
    exit_spec = importlib.util.spec_from_file_location(
        "exit_selftest", HERE / "kill-injection-exit-test.py")
    exit_test = importlib.util.module_from_spec(exit_spec)
    exit_spec.loader.exec_module(exit_test)
    exit_test.run()
    evidence = ["terminal anonymous trace tails require same-thread exit; incomplete traces and later activity refuse"]
    evidence.append(when_semantics(directory))
    paced_sync_is_no_position(directory)
    evidence.append("the time-paced sync of a staged file is no position; the syncs of the marker and .git are")
    dead_tracer_is_a_failure(directory)
    evidence.append("a caller kill whose tracer died or gave up is a failure, also on a whole last line")
    exiting_leader_snapshot()
    evidence.append("a leader dying between the two /proc reads stays owned; a live untraced or foreign one is refused")
    late_stop_regression()
    evidence.append("late stop/exit acknowledgements require original pidfd death proof; missed/failed kills remain failures")
    orphan_spec = importlib.util.spec_from_file_location(
        "orphan_selftest", HERE / "kill-injection-orphan-selftest.py")
    orphan = importlib.util.module_from_spec(orphan_spec)
    orphan_spec.loader.exec_module(orphan)
    orphan.run(HERE / "kill-injection-driver.py", directory / "orphan-tail")
    evidence.append("three forced parent-exits-during-vfork orphan stops resumed only after proven caller death; ownership and pre-cut negative controls passed")
    counted, _world = invoke(directory, "count")
    positions = counted["positions"]
    assert all(p["cpu"] == counted["affinity"][0] for p in positions)
    assert len(positions) == 8, positions
    assert len({key(position) for position in positions}) == len(positions)
    root_open = next(p for p in positions if p["process"] == "root" and p["syscall"] == "openat")
    assert root_open["ordinal"] > 1, root_open
    assert not any('"readme"' in p["detail"] or '/readme"' in p["detail"] for p in positions)
    assert positions[-1]["syscall"] == "write" and "root-done" in positions[-1]["detail"]
    for mode in ("caller", "tree"):
        hits = []
        for index, position in enumerate(positions):
            result, world = invoke(directory, f"{mode}-{index}", request(position, positions, mode))
            hit = result["killed"]
            assert result["affinity"] == counted["affinity"]
            assert hit is not None and key(hit) == key(position), (position, hit)
            hits.append(key(hit))
            if position["process"] != "root":
                assert (world / "root-done").exists() == (mode == "caller"), (mode, position)
                expected = {("openat", 1): b"", ("write", 1): b"child-first",
                            ("write", 2): b"child-firstchild-final"}
                assert (world / "child").read_bytes() == expected[position["syscall"], position["ordinal"]]
            # Recovery sees a dead process, not merely an exited tracer.
            stat = Path(f"/proc/{hit['pid']}/stat")
            if stat.exists():
                state = stat.read_text().rsplit(")", 1)[1].split()[0]
                assert state in {"Z", "X"}, (mode, position, state)
        assert len(hits) == len(set(hits)) and set(hits) == {key(p) for p in positions}
        evidence.append(f"{mode}: killed all {len(hits)} counted mutation positions exactly once")
    # subprocess uses vfork/clone-vfork on supported Python/Linux builds.
    nested = "import subprocess,sys; subprocess.run([sys.executable,'-S','-c',\"import os; os.write(1,b'child')\"],check=True)"
    vfork, _ = invoke(directory, "vfork", program=nested)
    assert any(p["process"] != "root" and p["syscall"] == "write" for p in vfork["positions"])
    evidence.append("subprocess/vfork descendant counted with stable birth lineage")
    # Threads share SIGSTOP/SIGCONT and die together in caller mode. They
    # retain separate syscall counters and stable birth identities.
    threaded = "import threading,os; ts=[threading.Thread(target=lambda: [os.write(1,b'thread') for _ in range(3)]) for _ in range(2)]; [t.start() for t in ts]; [t.join() for t in ts]"
    thread_count, _ = invoke(directory, "threads-count", program=threaded)
    assert len(thread_count["positions"]) == 6, thread_count
    assert len({p["process"] for p in thread_count["positions"]}) == 2
    for mode in ("caller", "tree"):
        thread_hits = []
        for index, position in enumerate(thread_count["positions"]):
            result, _ = invoke(directory, f"threads-{mode}-{index}",
                               request(position, thread_count["positions"], mode), threaded)
            assert key(result["killed"]) == key(position)
            thread_hits.append(key(result["killed"]))
        assert set(thread_hits) == {key(p) for p in thread_count["positions"]}
    evidence.append("thread groups: selected candidate held until all siblings acknowledged SIGSTOP")
    evidence.append("caller kills the calling thread group; tree kills separately grouped child via EXITKILL")
    evidence.append("pidfd death acknowledgements complete before recovery; no post-target child write occurred")
    nested_threads = "import threading,subprocess,sys; ts=[threading.Thread(target=lambda: subprocess.run([sys.executable,'-S','-c',\"import os; os.setpgrp(); os.write(1,b'child')\"],check=True)) for _ in range(2)]; [t.start() for t in ts]; [t.join() for t in ts]"
    nested_count, _ = invoke(directory, "thread-children", program=nested_threads)
    assert len(nested_count["positions"]) == 2
    assert len({p["process"] for p in nested_count["positions"]}) == 2
    assert all(p["process"].count(".") == 2 for p in nested_count["positions"])
    evidence.append("concurrent worker-thread descendants retain their actual spawning-thread lineage")
    # A short-lived tracee can exit between reading /proc/<tid>/stat and
    # /proc/<tid>/status. Linux then reports either ENOENT or ESRCH. Its
    # precise clone birth must still account for its buffered trace events.
    short_lived = "import threading,os; ts=[threading.Thread(target=lambda: None) for _ in range(80)]; [t.start() for t in ts]; [t.join() for t in ts]; os.write(1,b'done')"
    for index in range(3):
        vanished, _ = invoke(directory, f"vanished-threads-{index}", program=short_lived)
        assert vanished["code"] == 0 and vanished["stdout"] == "done"
        assert len(vanished["positions"]) == 1
        assert vanished["positions"][0]["process"] == "root"
    evidence.append("three 80-thread exit races retain exact birth/event accounting")
    missing = request(positions[-1], positions, "tree")
    missing["process"] = "root.99999"
    try:
        invoke(directory, "missing-target", missing)
    except AssertionError as error:
        assert "target counted position was never reached" in str(error), error
    else:
        raise AssertionError("an absent target was reported covered")
    diagnostics = json.loads((directory / "missing-target" / "result.json").read_text())
    assert isinstance(diagnostics["error"], str) and "Traceback" in diagnostics["traceback"]
    assert diagnostics["context"]["phase"] and diagnostics["context"]["killed"] is None
    evidence.append("missing target fails explicitly; vanished tracees never become synthetic hits")
    # Historical clone identity must never grant authority to signal a
    # non-traced task, nor accept a task traced by some other controller.
    class FakeProcess:
        pid = 700001
    controller = driver.Controller(FakeProcess(), "/world", None, "/artifacts", 0)
    controller.identities[700002] = "root"
    controller.leaders[700002] = 700002
    controller.birth_is_thread[700002] = True
    original_proc_info = driver.proc_info
    try:
        for error_type in (FileNotFoundError, ProcessLookupError):
            def vanished(_pid, error_type=error_type):
                raise error_type("owned tracee exited during procfs read")
            driver.proc_info = vanished
            historical = driver.Controller(FakeProcess(), "/world", None, "/artifacts", 0)
            historical.identities[700002] = "root"
            historical.leaders[700002] = 700002
            historical.birth_is_thread[700002] = True
            assert historical.identify(700003, parent_hint=700002, key_hint="root.1") == "root.1"
            assert historical.leaders[700003] == 700002
            assert not historical.descriptors
            try:
                historical.identify(700004)
            except driver.PendingBirth:
                pass
            else:
                raise AssertionError("vanished task without a parsed birth was guessed")
    finally:
        driver.proc_info = original_proc_info
    evidence.append("deterministic ENOENT/ESRCH guards retain exact parsed births and defer unknown births")
    snapshot = {"session": 700001, "tracer": 700099, "state": "t", "parent": 700001,
                "tgid": 700002, "group": 700001, "start": "1"}
    driver.proc_info = lambda _pid: dict(snapshot)
    try:
        try:
            controller.identify(700003, parent_hint=700002, key_hint="root.1")
        except driver.Failure as error:
            assert "refusing unowned tracee" in str(error)
        else:
            raise AssertionError("other-tracer process accepted as owned")
        snapshot["tracer"] = 0
        assert controller.identify(700003, parent_hint=700002, key_hint="root.1") == "root.1"
        assert 700003 not in controller.descriptors
        try:
            controller.send(700003, 9)
        except driver.Failure as error:
            assert "refusing unowned signal target" in str(error)
        else:
            raise AssertionError("historical birth granted live signal authority")
    finally:
        driver.proc_info = original_proc_info
    evidence.append("historical clone identity preserves bookkeeping; live signal ownership stays strict")
    driver.proc_info = lambda pid: {"session": 700001, "tracer": 0, "state": "t",
                                   "parent": 700001, "tgid": pid, "group": 700001, "start": "1"}
    try:
        restarted = driver.Controller(FakeProcess(), "/world", None, "/artifacts", 0)
        restarted.identities[700002] = "root"
        restarted.leaders[700002] = 700002
        restarted.consume("700002 clone3({flags=CLONE_THREAD}, 88) = ? ERESTARTNOINTR (To be restarted)")
        restarted.consume("700002 clone3({flags=CLONE_THREAD}, 88) = 700003")
        assert restarted.identities[700003] == "root.1"
        assert restarted.births[700002] == 1
        interrupted = driver.fingerprint("write", "write(1<pipe:[1]>, \"x\", 1) = ? ERESTARTSYS (To be restarted)",
                                         driver.Normalizer("/world", "/artifacts"))
        assert "result=ERESTARTSYS" in interrupted
    finally:
        driver.proc_info = original_proc_info
    evidence.append("kernel-restarted clone retains one birth; interrupted mutations retain restart result class")
    # An intentionally altered syscall must fail, never silently claim a hit.
    altered = dict(positions[0], syscall="unlink", mode="tree")
    altered["prefix"] = [{k: altered[k] for k in ("syscall", "ordinal", "mutation", "fingerprint")}]
    try:
        invoke(directory, "divergent", altered)
    except AssertionError as error:
        assert "non-deterministic syscall prefix" in str(error), error
    else:
        raise AssertionError("changed baseline position was accepted")
    evidence.append("changed syscall prefix rejected before any target kill")
    try:
        invoke(directory, "wrong-path", request(positions[0], positions, "tree"),
               PROGRAM.replace("'/made'", "'/wrong-owner-path'"))
    except AssertionError as error:
        assert "non-deterministic syscall prefix" in str(error), error
    else:
        raise AssertionError("different owner path was accepted")
    evidence.append("different owner path rejected; generated filename aliases preserve producer identity")
    first = driver.Normalizer("/world", "/artifacts")
    second = driver.Normalizer("/world", "/artifacts")
    names = {"root.1": "write-abc-0123456789abcdef.tmp",
             "root.2": "write-def-fedcba9876543210.tmp"}
    aliases = {}
    for normalizer, order in ((first, ["root.1", "root.2"]),
                              (second, ["root.2", "root.1"])):
        for producer in order:
            normalizer.process = producer
            alias = normalizer.normalize(names[producer])
            if producer in aliases:
                assert aliases[producer] == alias
            aliases[producer] = alias
    assert aliases["root.1"] != aliases["root.2"]
    second.process = "root.3"
    assert second.normalize(names["root.1"]) == aliases["root.1"]
    evidence.append(f"count/replay traced-command CPU affinity {counted['affinity']}")
    evidence.append(f"counted run elapsed {counted['elapsed_ms']}ms")
    report = "\n".join(evidence) + "\n"
    (directory / "selftest.txt").write_text(report)
    print(report, end="")


if __name__ == "__main__":
    if len(sys.argv) > 1:
        main(Path(sys.argv[1]).resolve())
    else:
        with tempfile.TemporaryDirectory(prefix="ckpt-kill-selftest-") as temporary:
            main(Path(temporary))
