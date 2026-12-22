#!/usr/bin/env python3
"""Force Caller replay's parent-exits-during-vfork orphan-stop schedule.

No ckpt, compiler, or product seams. --driver can name an exported pristine
baseline. The slow-reader wrapper changes scheduling only: all trace lines,
ownership checks and signals still go through the supplied real controller.
"""

import argparse
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import threading
import time
from unittest import mock


PROGRAM = r'''
import ctypes, os, subprocess, sys, threading, time
from pathlib import Path
root = Path(sys.argv[1])
(root / 'parent').write_text(str(os.getpid()))
selected = subprocess.run([sys.executable, '-S', '-c', "import os; os.write(1,b'selected-cut')"])
if selected.returncode == 0:
    sys.exit(0)
assert selected.returncode == -9
# CDLL releases the GIL while posix_spawn blocks in vfork. A FIFO file
# action keeps its child before exec until the external supervisor sees
# parent death. No compiled helper or timing-only race is necessary.
libc = ctypes.CDLL(None, use_errno=True)
libc.posix_spawn_file_actions_init.argtypes = [ctypes.c_void_p]
libc.posix_spawn_file_actions_addopen.argtypes = [ctypes.c_void_p, ctypes.c_int,
                                               ctypes.c_char_p, ctypes.c_int, ctypes.c_uint]
libc.posix_spawn.argtypes = [ctypes.POINTER(ctypes.c_int), ctypes.c_char_p,
                           ctypes.c_void_p, ctypes.c_void_p,
                           ctypes.POINTER(ctypes.c_char_p), ctypes.POINTER(ctypes.c_char_p)]
actions = ctypes.create_string_buffer(512)
assert libc.posix_spawn_file_actions_init(actions) == 0
assert libc.posix_spawn_file_actions_addopen(actions, 99, os.fsencode(root / 'gate'), os.O_RDONLY, 0) == 0
late = "import os,sys; os.write(1,b'late-tail-ran'); open(sys.argv[1]+'/late-done','w').write('done')"
args = [os.fsencode(sys.executable), b'-S', b'-c', late.encode(), os.fsencode(root)]
argv = (ctypes.c_char_p * (len(args)+1))(*args, None)
env = [os.fsencode(k+'='+v) for k,v in os.environ.items()]
envp = (ctypes.c_char_p * (len(env)+1))(*env, None)
def spawn():
    pid = ctypes.c_int()
    result = libc.posix_spawn(ctypes.byref(pid), args[0], actions, None, argv, envp)
    os._exit(90 + result)
worker = threading.Thread(target=spawn)
worker.start()
children = root / 'orphan'
until = time.monotonic() + 5
while time.monotonic() < until:
    spawned = Path('/proc/self/task/'+str(worker.native_id)+'/children').read_text().split()
    if spawned:
        children.write_text(spawned[0])
        os._exit(1)
    time.sleep(.001)
os._exit(92)
'''


WRAPPER = r'''
import importlib.util, pathlib, sys, time
spec = importlib.util.spec_from_file_location('controller', sys.argv.pop(1))
d = importlib.util.module_from_spec(spec); spec.loader.exec_module(d)
selftest = importlib.util.spec_from_file_location('orphan_selftest', sys.argv.pop(1))
o = importlib.util.module_from_spec(selftest); selftest.loader.exec_module(o)
consume = d.Controller.consume
waited = False
def slow_reader(self, line):
    global waited
    if self.killed and not waited:
        waited = True
        root = pathlib.Path(self.root)
        until = time.monotonic()+5
        while time.monotonic()<until:
            if o.orphaned(d, root):
                break
            time.sleep(.001)
        else:
            raise d.Failure('fixture never reached orphaned vfork schedule')
    return consume(self, line)
d.Controller.consume = slow_reader
sys.exit(d.main())
'''


def load_driver(path):
    spec = importlib.util.spec_from_file_location('orphan_driver', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def orphaned(driver, root):
    """Whether the vfork child has lost the process that created it.

    The creator is a worker thread. Its group leader can be a zombie while
    the worker still waits in vfork: the child is then still its child, and
    letting it exec would complete the clone this fixture needs to lose.
    Only the child's own parent link shows that the worker is gone.
    """
    if not (root / 'orphan').exists():
        return False
    parent = int((root / 'parent').read_text())
    try:
        if driver.proc_info(parent)['state'] not in {'Z', 'X'}:
            return False
    except (FileNotFoundError, ProcessLookupError):
        pass
    # The dead leader wrote this file, so it is complete.
    child = int((root / 'orphan').read_text())
    return driver.proc_info(child)['parent'] != parent


def negative_controls(driver):
    selected = dict(process='root.child', pid=888, syscall='write', ordinal=1,
                    mutation=1, fingerprint='write <ipc> result=ok', mode='caller')
    class Process:
        pid = 777

    def controller():
        c = driver.Controller(Process(), '/world', selected, '/artifacts', 0)
        c.killed = selected
        c.leaders[888] = 888
        c.group_death_acknowledged = lambda _leader: True
        return c

    stop = '--- stopped by SIGSTOP ---'
    for setting in ('no-hit', 'live-selected', 'pre-cut', 'replaying-pre-cut'):
        c = controller()
        if setting == 'no-hit': c.killed = None
        if setting == 'live-selected': c.group_death_acknowledged = lambda _leader: False
        if setting == 'pre-cut': c.deferred[999].append(('999 write(1, "x", 1) = 1', True))
        if setting == 'replaying-pre-cut': c.replaying_pre_cut = True
        with mock.patch.object(driver.signal, 'pidfd_send_signal') as send:
            assert not c.resume_orphan_tail(999, stop), setting
            send.assert_not_called()
        assert c.killed is (None if setting == 'no-hit' else selected)

    info = dict(tgid=999, session=777, tracer=777, start='123', state='T')
    for setting in ('wrong-tracer', 'wrong-session', 'changed-start', 'siblings', 'selected-group'):
        c = controller()
        first = dict(info)
        after = dict(info)
        if setting == 'wrong-tracer': first['tracer'] = 778
        if setting == 'wrong-session': first['session'] = 778
        if setting == 'changed-start': after['start'] = '456'
        if setting == 'selected-group': first['tgid'] = 888
        c.owned_pidfd = lambda _pid: os.open('/dev/null', os.O_RDONLY)
        entries = [Path('/proc/999/task/999'), Path('/proc/999/task/1000')]
        with mock.patch.object(driver, 'proc_info', side_effect=[first, after]), \
                mock.patch.object(driver.Path, 'iterdir', return_value=iter(entries)), \
                mock.patch.object(driver.signal, 'pidfd_send_signal') as send:
            try:
                c.resume_orphan_tail(999, stop)
            except driver.Failure:
                pass
            else:
                raise AssertionError(setting+' granted signal authority')
            send.assert_not_called()
        assert c.killed is selected and not c.orphan_tails

    c = controller()
    c.deferred[999].append(('999 write(1, "x", 1) = 1', True))
    c.orphan_tails[999] = dict(fd=-1, start='123')
    c.dead = lambda _fd: True
    try:
        c.check_pending()
    except driver.Failure as error:
        assert 'unresolved process births' in str(error)
    else:
        raise AssertionError('pre-cut deferred event disappeared after a hit')

    for owned in (False, True):
        c = controller()
        c.deferred[999].append(('999 write(1, "x", 1) = 1', False))
        if owned:
            c.orphan_tails[999] = dict(fd=-1, start='123')
        c.dead = lambda _fd: False
        try:
            c.check_pending()
        except driver.Failure as error:
            assert 'unresolved process births' in str(error)
        else:
            raise AssertionError('unknown or still-live post-cut tail was accepted')

    c = controller()
    c.identities[999] = 'root.other'
    c.leaders[999] = 999
    c.history['root.other', 1] = dict(syscall='write', ordinal=1, mutation=1,
                                    fingerprint='wrong-before-cut')
    c.deferred[999].append(('999 write(1<pipe:[1]>, "x", 1) = 1', True))
    try:
        c.replay_deferred(999)
    except driver.Failure as error:
        assert 'non-deterministic syscall prefix' in str(error)
    else:
        raise AssertionError('pre-cut replay bypassed history after selected kill')

    c = controller()
    c.killed = None
    c.identities[888] = selected['process']
    c.pending_stop[888] = (selected, 'write', 'write(1, "x", 1) = 1')
    def failed_send(*_args):
        raise ProcessLookupError('fixture failed selected signal')
    c.send = failed_send
    try:
        c.completed_stop(888)
    except ProcessLookupError:
        pass
    else:
        raise AssertionError('failed selected signal was credited')
    assert c.killed is None


def run(driver_path, directory, repetitions=3, controls=True):
    directory.mkdir(parents=True, exist_ok=False)
    driver = load_driver(driver_path)
    if controls:
        negative_controls(driver)
    wrapper = directory / 'slow-reader.py'
    wrapper.write_text(WRAPPER)
    baseline = None
    receipts = []
    for name in ['count'] + [f'caller-{i}' for i in range(1, repetitions+1)]:
        world = directory / (name+'-world')
        world.mkdir()
        os.mkfifo(world / 'gate')
        artifacts = directory / name
        command = [sys.executable, str(wrapper), str(driver_path), str(Path(__file__).resolve()),
                   '--root', str(world),
                   '--artifacts', str(artifacts), '--timeout', '6']
        if baseline is not None:
            position = next(p for p in baseline['positions']
                            if p['process'] != 'root' and p['syscall'] == 'write')
            target = dict(position, mode='caller')
            fields = ('syscall','ordinal','mutation','fingerprint')
            target['prefix'] = [{k:p[k] for k in fields} for p in baseline['positions']
                                if p['process']==position['process'] and p['mutation']<=position['mutation']]
            target['history'] = [{k:p[k] for k in ('process',)+fields} for p in baseline['positions']]
            target_file = directory / (name+'-target.json')
            target_file.write_text(json.dumps(target))
            command += ['--target', str(target_file)]
        command += ['--',sys.executable,'-S','-c',PROGRAM,str(world)]
        finished = threading.Event()
        def release_gate():
            while not finished.wait(.001):
                try:
                    if not orphaned(driver, world):
                        continue
                except (FileNotFoundError, ProcessLookupError):
                    return  # the controller failed and took the child with it
                try:
                    fd = os.open(world/'gate', os.O_WRONLY|os.O_NONBLOCK)
                except OSError:
                    continue
                os.close(fd)
                return
        supervisor = threading.Thread(target=release_gate)
        supervisor.start()
        try:
            output = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    timeout=20, env=dict(os.environ, PYTHONDONTWRITEBYTECODE='1'))
        finally:
            finished.set()
            supervisor.join()
        result = json.loads((artifacts/'result.json').read_text())
        receipts.append(dict(name=name, command=command, exit=output.returncode, result=result))
        (directory/'receipts.json').write_text(json.dumps(receipts,indent=2))
        if 'error' in result:
            raise AssertionError(result['error'])
        assert output.returncode == 0 and 'skip' not in result, result
        if baseline is None:
            baseline = result
            assert baseline['code']==0
            continue
        assert all(result['killed'][k]==target[k] for k in ('process',)+fields), result
        trace = (artifacts/'strace').read_text()
        assert 'CLONE_VFORK' in trace and re_search_lost_clone(trace), 'birth-race guard did not fire'
        assert result['orphan_tails_resumed'], 'owned orphan-stop resume guard did not fire'
        assert (world/'late-done').read_text()=='done', 'late child failed to finish'
        for tail in result['orphan_tails_resumed']:
            try:
                current = driver.proc_info(tail['pid'])
            except (FileNotFoundError, ProcessLookupError):
                continue
            assert current['start'] != tail['start'] or current['state'] in {'Z','X'}, tail
    (directory/'selftest.txt').write_text(f'{repetitions} forced orphan-stop schedules completed; ownership/pre-cut negative controls={controls}\n')


def re_search_lost_clone(trace):
    import re
    return re.search(r'<\.\.\. (?:clone3|clone|vfork) resumed>\)\s+= \?\s*$', trace, re.M)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--driver', type=Path, default=Path(__file__).with_name('kill-injection-driver.py'))
    parser.add_argument('--artifacts', type=Path, required=True)
    parser.add_argument('--repetitions', type=int, default=3)
    parser.add_argument('--no-controls', action='store_true')
    args = parser.parse_args()
    run(args.driver.resolve(), args.artifacts.resolve(), args.repetitions, not args.no_controls)
