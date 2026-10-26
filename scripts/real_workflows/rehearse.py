#!/usr/bin/env python3
"""Retained Linux rehearsal with distinct outer wait4 and inner GNU time RSS."""
import argparse
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time

POLICY = b'# Real workflow protocol v1: all eligible files except this fixture\n/real-workflow-ignored/\n'
RESERVED = {'real-workflow-notes', 'real-workflow-ignored'}
RSS_METHOD = 'gnu-time-v1'
RSS_SCOPE = ('Inner GNU time child ru_maxrss in KiB, with a small supervisor/cwd-launcher '
             'floor; may include maxima from waited descendants, not aggregate concurrent '
             'process-tree memory or a perfect exec-only allocation measurement.')
TIME_FORMAT = 'real-workflow-time-v1 %M %x'



def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def dump(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + '\n')


def sha(path):
    h = hashlib.sha256()
    with path.open('rb') as f:
        for block in iter(lambda: f.read(1024 * 1024), b''):
            h.update(block)
    return h.hexdigest()


def inventory(root, selected=False):
    """Independent lstat walk: no links followed; bytes and ordinary modes only."""
    result = {}
    def visit(directory, prefix):
        for entry in sorted(os.scandir(directory), key=lambda x: x.name):
            rel = prefix + entry.name
            parts = rel.split('/')
            if selected and (any(p in {'.git', '.jj', '.sl'} for p in parts)
                             or rel == '.checkpoint-workspace'
                             or parts[0] == 'real-workflow-ignored'):
                continue
            s = entry.stat(follow_symlinks=False)
            if stat.S_ISLNK(s.st_mode):
                result[rel] = {'kind': 'link', 'target': os.readlink(entry.path)}
            elif stat.S_ISDIR(s.st_mode):
                visit(entry.path, rel + '/')
            elif stat.S_ISREG(s.st_mode):
                result[rel] = {'kind': 'file', 'size': s.st_size,
                               'mode': stat.S_IMODE(s.st_mode), 'sha256': sha(Path(entry.path))}
            else:
                raise RuntimeError('special file: ' + rel)
    visit(root, '')
    return result


def sizes(root):
    logical = allocated = files = links = 0
    for directory, dirs, names in os.walk(root, followlinks=False):
        for name in dirs + names:
            s = os.lstat(Path(directory) / name)
            allocated += s.st_blocks * 512
            if stat.S_ISREG(s.st_mode):
                logical += s.st_size
                files += 1
            elif stat.S_ISLNK(s.st_mode):
                links += 1
    return dict(logical_bytes=logical, allocated_bytes=allocated, files=files, links=links)


def compare(expected, actual, path):
    missing = sorted(expected.keys() - actual.keys())
    extra = sorted(actual.keys() - expected.keys())
    changed = sorted(p for p in expected.keys() & actual.keys() if expected[p] != actual[p])
    report = dict(equal=not (missing or extra or changed), expected_entries=len(expected),
                  actual_entries=len(actual), missing=missing, extra=extra, changed=changed)
    dump(path, report)
    require(report['equal'], 'inventory mismatch; see ' + str(path))


class MemorySupervisor:
    """A native post-exec supervisor avoids the large Python parent's RSS floor."""
    def __init__(self, env):
        self.path = Path('/usr/bin/time').resolve(strict=True)
        self.digest = sha(self.path)
        version = subprocess.run([str(self.path), '--version'], env=env,
                                 capture_output=True, text=True, timeout=5, check=True).stdout
        require(version.startswith('time (GNU Time) '), 'GNU time required at /usr/bin/time')
        self.identity = dict(path=str(self.path), sha256=self.digest,
                             bytes=self.path.stat().st_size, version=version)

    def verify(self):
        require(sha(self.path) == self.digest, 'RSS supervisor binary changed')

    def measurement(self, report, outer_exit, timed_out):
        result = dict(method=RSS_METHOD, supervisor=self.identity, scope=RSS_SCOPE,
                      raw_report=str(report), available=False, peak_rss_kib=None,
                      child_exit_code=None)
        if timed_out:
            result['unavailable_reason'] = 'process group killed at deadline; no complete inner measurement'
            return result
        with report.open('r', encoding='ascii') as stream:
            raw = stream.read(4097)
        require(len(raw) <= 4096, 'oversized GNU time report')
        lines = raw.splitlines()
        require(len(lines) in {1, 2}, 'invalid GNU time report')
        match = re.fullmatch(r'real-workflow-time-v1 ([0-9]+) ([0-9]+)', lines[-1])
        require(match is not None, 'missing GNU time measurement marker')
        peak, child_status = map(int, match.groups())
        child_exit = child_status
        if len(lines) == 2:
            signaled = re.fullmatch(r'Command terminated by signal ([0-9]+)', lines[0])
            nonzero = re.fullmatch(r'Command exited with non-zero status ([0-9]+)', lines[0])
            require(signaled is not None or nonzero is not None, 'unexpected GNU time diagnostic')
            if signaled:
                signum = int(signaled[1])
                require(signum in signal.valid_signals() and child_status == 0
                        and outer_exit == 128 + signum, 'inconsistent GNU time signal report')
                child_exit = -signum
            else:
                require(int(nonzero[1]) == child_status != 0, 'inconsistent GNU time exit report')
        require(outer_exit == (128 - child_exit if child_exit < 0 else child_exit),
                'inner and outer command exit disagree')
        result.update(available=True, peak_rss_kib=peak, child_exit_code=child_exit,
                      raw_report_sha256=sha(report))
        return result


class Commands:
    def __init__(self, root, timeout):
        self.root, self.timeout, self.counter = root, timeout, 0
        self.context = {}
        self.logs = root / 'logs'
        self.logs.mkdir()
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith(('CHECKPOINT_', 'CKPT_', 'GIT_'))}
        self.env.update(GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL='/dev/null',
                        GIT_OPTIONAL_LOCKS='0', GIT_NO_REPLACE_OBJECTS='1', GIT_TERMINAL_PROMPT='0', LC_ALL='C')
        self.memory = MemorySupervisor(self.env)
        dump(root / 'rss-supervisor.json', self.memory.identity)

    def run(self, argv, label, cwd=None, json_output=False):
        """Preserve raw outer usage; measure inner child after native supervisor exec."""
        self.counter += 1
        prefix = self.logs / ('%04d-' % self.counter + label)
        argv = [str(a) for a in argv]
        # cwd is implemented by a tiny shell exec; no interpolated command text.
        if cwd is not None:
            argv = ['/bin/sh', '-c', 'cd -- "$1" && shift && exec "$@"', 'rehearsal', str(cwd), *argv]
        report = prefix.with_suffix('.time')
        spawn_argv = [str(self.memory.path), '-o', str(report), '-f', TIME_FORMAT, '--', *argv]
        self.memory.verify()
        dump(prefix.with_suffix('.command.json'), {'argv': argv, 'spawn_argv': spawn_argv,
                                                  'timeout_seconds': self.timeout,
                                                  'rss_supervisor': self.memory.identity})
        out, err = prefix.with_suffix('.stdout'), prefix.with_suffix('.stderr')
        start = time.monotonic_ns()
        pid = None
        reaped = False
        timed_out = False
        try:
            actions = [(os.POSIX_SPAWN_OPEN, 1, str(out), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600),
                       (os.POSIX_SPAWN_OPEN, 2, str(err), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)]
            pid = os.posix_spawn(spawn_argv[0], spawn_argv, self.env, file_actions=actions, setsid=True)
            def expired(_signum, _frame):
                raise TimeoutError('command timed out')
            old = signal.signal(signal.SIGALRM, expired)
            signal.setitimer(signal.ITIMER_REAL, self.timeout)
            try:
                try:
                    _, status, usage = os.wait4(pid, 0)
                except TimeoutError:
                    timed_out = True
                    try:
                        os.killpg(pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    _, status, usage = os.wait4(pid, 0)
                reaped = True
            finally:
                signal.setitimer(signal.ITIMER_REAL, 0)
                signal.signal(signal.SIGALRM, old)
            wall_ns = time.monotonic_ns() - start
            outer_exit = os.waitstatus_to_exitcode(status)
            self.memory.verify()
            measurement = self.memory.measurement(report, outer_exit, timed_out)
            measurement['raw_report'] = str(report.relative_to(self.root))
            receipt = dict(context=self.context.copy(), label=label, argv=argv, spawn_argv=spawn_argv,
                           wall_ns=wall_ns, outer_exit_code=outer_exit,
                           exit_code=outer_exit if timed_out else measurement['child_exit_code'],
                           timed_out=timed_out, rss_measurement=measurement,
                           user_seconds=usage.ru_utime, system_seconds=usage.ru_stime,
                           peak_rss_kib=usage.ru_maxrss, input_blocks=usage.ru_inblock,
                           output_blocks=usage.ru_oublock, log=str(prefix.relative_to(self.root)))
            dump(prefix.with_suffix('.receipt.json'), receipt)
            with (self.root / 'commands.jsonl').open('a') as f:
                f.write(json.dumps(receipt) + '\n')
            require(not timed_out and receipt['exit_code'] == 0, 'command failed: ' + str(prefix))
            return json.loads(out.read_text()) if json_output else out.read_bytes()
        except BaseException as e:
            if pid is not None and not reaped:
                try:
                    os.killpg(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                try:
                    os.waitpid(pid, 0)
                except ChildProcessError:
                    pass
            if not prefix.with_suffix('.receipt.json').exists():
                dump(prefix.with_suffix('.receipt.json'), {
                    'error': str(e), 'error_type': type(e).__name__, 'argv': argv,
                    'spawn_argv': spawn_argv,
                    'rss_measurement': dict(method=RSS_METHOD, supervisor=self.memory.identity,
                                            scope=RSS_SCOPE, available=False, peak_rss_kib=None,
                                            child_exit_code=None,
                                            raw_report=str(report.relative_to(self.root)),
                                            unavailable_reason='command interrupted or measurement failed')})
            raise


def git(repo, *args):
    return ['git', '--no-optional-locks', '-C', str(repo), *args]


def export_tree(repo, revision, out, commands, allow_uninitialized_gitlinks=False):
    require(re.fullmatch(r'[0-9a-f]{40}|[0-9a-f]{64}', revision) is not None, 'need full commit SHA')
    resolved = commands.run(git(repo, 'rev-parse', revision + '^{commit}'), 'resolve').decode().strip()
    require(resolved == revision, 'commit mismatch')
    raw = commands.run(git(repo, 'ls-tree', '-rlz', revision), 'tree')
    entries = []
    git_tree = []
    omitted_gitlinks = []
    for row in raw.split(b'\0'):
        if not row:
            continue
        metadata, raw_path = row.split(b'\t', 1)
        mode, kind, oid, length = metadata.split()
        path = raw_path.decode('utf-8', errors='strict')
        parts = path.split('/')
        require(not path.startswith('/') and all(p not in {'..', '.', ''} for p in parts), 'unsafe Git path')
        require(parts[0] not in RESERVED, 'fixture name collision')
        git_tree.append({'path': path, 'mode': mode.decode(), 'kind': kind.decode(),
                         'oid': oid.decode(), 'bytes': None if length == b'-' else int(length)})
        if kind == b'commit' and mode == b'160000':
            omitted_gitlinks.append({'path': path, 'commit': oid.decode()})
            continue
        require(kind == b'blob' and mode in {b'100644', b'100755', b'120000'}, 'unsupported Git mode at ' + path)
        entries.append((mode, oid, int(length), path))
    dump(out.parent / 'git-tree.json', git_tree)
    dump(out.parent / 'gitlink-policy.json', {
        'policy': 'uninitialized-gitlinks-omitted' if allow_uninitialized_gitlinks else 'strict-refusal',
        'omitted_gitlinks': omitted_gitlinks,
        'scope': 'committed blobs only; gitlink commits and submodule working contents are not exported'})
    require(allow_uninitialized_gitlinks or not omitted_gitlinks,
            'gitlinks refuse by default; see gitlink-policy.json; explicitly allow only uninitialized gitlink omission')
    out.mkdir()
    # Streaming raw blobs bypass export-ignore/export-subst and all checkout filters.
    # A Linux alarm bounds blocking batch reads; finally always kills/reaps Git.
    stderr = (out.parent / 'cat-file.stderr').open('xb')
    proc = subprocess.Popen(git(repo, 'cat-file', '--batch'), stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=stderr, env=commands.env,
                            start_new_session=True)
    def expired(_signum, _frame):
        raise TimeoutError('Git tree export timed out')
    old = signal.signal(signal.SIGALRM, expired)
    signal.setitimer(signal.ITIMER_REAL, commands.timeout)
    try:
        for mode, oid, length, rel in entries:
            proc.stdin.write(oid + b'\n')
            proc.stdin.flush()
            header = proc.stdout.readline().split()
            require(header == [oid, b'blob', str(length).encode()], 'cat-file header mismatch')
            path = out / rel
            parent = out
            for component in PurePosixPath(rel).parts[:-1]:
                parent = parent / component
                if os.path.lexists(parent):
                    require(stat.S_ISDIR(parent.lstat().st_mode), 'unsafe parent in Git tree')
                else:
                    parent.mkdir()
            if mode == b'120000':
                require(length <= 65536, 'oversized symlink')
                target = proc.stdout.read(length)
                require(len(target) == length, 'short link')
                os.symlink(target.decode('utf-8', errors='strict'), path)
            else:
                left = length
                with path.open('xb') as f:
                    while left:
                        block = proc.stdout.read(min(left, 1024 * 1024))
                        require(block, 'short blob')
                        f.write(block)
                        left -= len(block)
                path.chmod(0o755 if mode == b'100755' else 0o644)
            require(proc.stdout.read(1) == b'\n', 'cat-file separator mismatch')
        proc.stdin.close()
        require(proc.wait(timeout=commands.timeout) == 0, 'cat-file failed')
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, old)
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGKILL)
        proc.wait()
        proc.stdout.close()
        if not proc.stdin.closed:
            proc.stdin.close()
        stderr.close()
    inv = inventory(out)
    dump(out.parent / 'inventory.json', inv)
    dump(out.parent / 'export.json', {'commit': revision, 'source': str(repo), 'entries': len(entries),
                                    'inventory_sha256': sha(out.parent / 'inventory.json'),
                                    'git_tree_sha256': sha(out.parent / 'git-tree.json'),
                                    'gitlink_policy': 'uninitialized-gitlinks-omitted' if allow_uninitialized_gitlinks else 'strict-refusal',
                                    'omitted_gitlinks': omitted_gitlinks, 'sizes': sizes(out)})


def freeze(args, root, commands):
    manifest = json.loads(args.manifest.read_text())
    require(isinstance(manifest, list) and manifest, 'manifest must be nonempty list')
    names = set()
    for item in manifest:
        name = item['name']
        require(re.fullmatch('[a-zA-Z0-9_-]+', name) and name not in names, 'invalid/duplicate corpus name')
        names.add(name)
        destination = root / name
        destination.mkdir()
        export_tree(Path(item['repo']).resolve(strict=True), item['commit'], destination / 'tree', commands,
                    args.allow_uninitialized_gitlinks)
        item['extraction'] = json.loads((destination / 'export.json').read_text())
    dump(root / 'corpus.json', manifest)


def identify(build):
    require(re.fullmatch(r'[0-9a-f]{40}|[0-9a-f]{64}', build['source_sha']) is not None, 'full source SHA required')
    require(build['profile'] in {'release', 'dist'}, 'release/dist profile required')
    for key in ['ckpt', 'recover']:
        path = Path(build[key]).resolve(strict=True)
        require(path.is_file() and os.access(path, os.X_OK), 'binary not executable')
        build[key] = str(path)
        build[key + '_sha256'] = sha(path)
        build[key + '_bytes'] = path.stat().st_size
    # Build provenance is an operator declaration. Hashes identify observed binaries.
    return build


def status_check(value, expected, changes=None):
    require(value['verdict'] == 'ok' and value['vcs']['kind'] == 'git', 'status did not fully observe Git tree')
    require(value['policy']['source'] == 'tree' and value['policy']['patterns'] == 1, 'wrong selection policy')
    require(value['saved']['state'] == expected, 'wrong saved verdict: ' + repr(value['saved']))
    if changes:
        require(all(value['saved'][key] == n for key, n in changes.items()), 'wrong change counts')


def prepare_git_baseline(source, commands):
    """Finish all owned Git object maintenance before taking the witness."""
    commands.run(git(source, 'init', '--quiet'), 'git-init')
    # Set these before add/commit can ask Git to spawn background maintenance.
    for key, value in [('user.name', 'Workflow rehearsal'), ('user.email', 'rehearsal@example.invalid'),
                       ('core.hooksPath', '/dev/null'), ('commit.gpgsign', 'false'),
                       ('gc.auto', '0'), ('gc.autoDetach', 'false'),
                       ('maintenance.auto', 'false'), ('maintenance.autoDetach', 'false')]:
        commands.run(git(source, 'config', key, value), 'git-config')
    commands.run(git(source, 'add', '--all', '--force'), 'git-add')
    commands.run(git(source, 'commit', '--quiet', '--no-verify', '-m', 'Frozen corpus baseline'), 'git-commit')
    # A realistic packed metadata baseline, with an explicitly foreground GC.
    # Only this owned repository is affected; no original history is present.
    commands.run(git(source, 'gc', '--no-detach', '--prune=never'), 'git-foreground-pack')
    require(not (source / '.git/gc.pid').exists(), 'Git maintenance still active after foreground baseline')


def run_round(root, commands, tree, build, round_number):
    source, store = root / 'source', root / 'store'
    shutil.copytree(tree, source, symlinks=True, copy_function=shutil.copy2)
    # Original policy is retained in the frozen tree; this copy declares its own.
    policy = source / '.ckptignore'
    if policy.is_symlink():
        policy.unlink()
    policy.write_bytes(POLICY)
    # Each owned copy has fresh, local Git metadata; never shares original objects.
    prepare_git_baseline(source, commands)
    notes = source / 'real-workflow-notes'
    notes.mkdir()
    (notes / 'agent notes.md').write_bytes(b'Untracked agent plan before save.\n')
    (notes / 'agent notes.md').chmod(0o640)
    (notes / 'executable.sh').write_bytes(b'#!/bin/sh\nexit 0\n')
    (notes / 'executable.sh').chmod(0o755)
    os.symlink('agent notes.md', notes / 'note-link')
    ignored = source / 'real-workflow-ignored'
    ignored.mkdir()
    (ignored / 'scratch.bin').write_bytes(b'not selected\n')
    before_git = inventory(source / '.git')
    ckpt, recover = build['ckpt'], build['recover']
    def ck(verb, *extra, phase=None):
        commands.context['phase'] = phase or verb
        return commands.run([ckpt, verb, '--store', store, '--root', source, '--json', *extra], verb,
                            cwd=source, json_output=True)
    def status(phase):
        commands.context['phase'] = phase
        return commands.run([ckpt, 'ws', 'status', source, '--store', store, '--json'], 'status',
                            cwd=source, json_output=True)
    ck('init', '--project', 'real-workflow')
    expected = inventory(source, selected=True)
    dump(root / 'expected-initial.json', expected)
    first = ck('save', phase='initial-save')
    require(first['unchanged'] is False, 'initial save unchanged')
    status_check(status('initial-clean-status'), 'saved')
    unchanged = ck('save', phase='nochange-save')
    require(unchanged['unchanged'] is True and unchanged['checkpoint_id'] == first['checkpoint_id'], 'no-change save wrote checkpoint')
    status_check(status('nochange-clean-status'), 'saved')
    # Real tracked file, not the fixture note; preserve exact mtime and file length.
    candidates = [p for p, e in expected.items() if e['kind'] == 'file' and e['size'] > 0
                  and not p.startswith('real-workflow-') and p != '.ckptignore']
    require(candidates, 'no nonempty tracked file to edit')
    edited = source / sorted(candidates)[0]
    stamp = edited.stat()
    with edited.open('r+b') as f:
        byte = f.read(1)
        f.seek(0)
        f.write(bytes([byte[0] ^ 1]))
    os.utime(edited, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
    require(edited.stat().st_size == stamp.st_size and edited.stat().st_mtime_ns == stamp.st_mtime_ns,
            'edit metadata preservation failed')
    dump(root / 'controlled-edit.json', {'path': str(edited.relative_to(source)), 'size': stamp.st_size,
                                        'mtime_ns': stamp.st_mtime_ns})
    status_check(status('preserved-mtime-dirty-status'), 'unsaved', {'added': 0, 'modified': 1, 'removed': 0})
    second = ck('save', phase='preserved-mtime-edit-save')
    require(second['unchanged'] is False and second['checkpoint_id'] != first['checkpoint_id'], 'edit not saved')
    status_check(status('edited-clean-status'), 'saved')
    edited_expected = inventory(source, selected=True)
    dump(root / 'expected-edited.json', edited_expected)
    # Delete a tracked source file and add untracked note, while retaining edit.
    deleted = next((p for p in sorted(candidates) if source / p != edited), None)
    require(deleted is not None, 'need two nonempty tracked files')
    (source / deleted).unlink()
    (notes / 'followup.txt').write_bytes(b'Untracked follow-up after deletion.\n')
    status_check(status('delete-add-dirty-status'), 'unsaved', {'added': 1, 'modified': 0, 'removed': 1})
    third = ck('save', phase='delete-add-save')
    require(third['unchanged'] is False and third['checkpoint_id'] != second['checkpoint_id'], 'delete/add not saved')
    status_check(status('final-clean-status'), 'saved')
    final_expected = inventory(source, selected=True)
    dump(root / 'expected-final.json', final_expected)
    source_before_recovery = inventory(source)
    for label, save, want in [('initial', first, expected), ('edited', second, edited_expected),
                              ('final', third, final_expected)]:
        out = root / ('recovered-' + label)
        require(not os.path.lexists(out), 'recovery path exists')
        commands.context['phase'] = 'recover-' + label
        receipt = commands.run([recover, '--store', store, '--ref', save['checkpoint_id'], '--out', out],
                               'recover-' + label, cwd=source, json_output=True)
        require(receipt['corrupt'] == 0 and receipt['bad'] == [], 'bad recovery receipt')
        got = inventory(out)
        dump(root / ('actual-' + label + '.json'), got)
        compare(want, got, root / ('comparison-' + label + '.json'))
        require(receipt['files'] == sum(e['kind'] == 'file' for e in want.values())
                and receipt['links'] == sum(e['kind'] == 'link' for e in want.values()), 'recovery count mismatch')
    compare(before_git, inventory(source / '.git'), root / 'git-preserved.json')
    compare(source_before_recovery, inventory(source), root / 'source-preserved.json')
    dump(root / 'sizes.json', {name: sizes(root / name) for name in
                              ['source', 'store', 'recovered-initial', 'recovered-edited', 'recovered-final']})
    dump(root / 'checkpoints.json', {'initial': first['checkpoint_id'], 'edited': second['checkpoint_id'],
                                     'final': third['checkpoint_id'], 'round': round_number})


def run(args, root, commands):
    require((args.corpus / 'SUCCESS').is_file(), 'incomplete frozen corpus')
    corpus = json.loads((args.corpus / 'corpus.json').read_text())
    builds = [identify(b) for b in json.loads(args.builds.read_text())]
    require(builds and len({b['name'] for b in builds}) == len(builds), 'need unique build names')
    for b in builds:
        require(re.fullmatch('[a-zA-Z0-9_-]+', b['name']), 'invalid build name')
    dump(root / 'builds.json', builds)
    dump(root / 'protocol.json', {'version': 2, 'rss_method': RSS_METHOD,
                                'rss_supervisor': commands.memory.identity, 'rounds': 3, 'selection_policy_utf8': POLICY.decode(),
                                'source_corpus': str(args.corpus), 'corpus_extraction': corpus, 'cache': 'warm OS cache; no eviction',
                                'build_provenance': 'operator declared; binary SHA256 observed',
                                'git_scope': 'fresh local baseline metadata only; not original Git backup'})
    for item in corpus:
        tree = args.corpus / item['name'] / 'tree'
        frozen = json.loads((tree.parent / 'inventory.json').read_text())
        compare(frozen, inventory(tree), root / (item['name'] + '-frozen-before.json'))
        for n in range(3):
            # Alternate build order; 3 rounds remain odd and deliberately unbalanced.
            ordered = builds if n % 2 == 0 else list(reversed(builds))
            for build in ordered:
                destination = root / ('%s-%s-round%d' % (item['name'], build['name'], n + 1))
                destination.mkdir()
                print(destination, flush=True)
                commands.context = {'corpus': item['name'], 'build': build['name'], 'round': n + 1}
                run_round(destination, commands, tree, build, n + 1)
        compare(frozen, inventory(tree), root / (item['name'] + '-frozen-after.json'))
    for b in builds:
        for key in ['ckpt', 'recover']:
            require(sha(Path(b[key])) == b[key + '_sha256'], 'binary changed during run')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--parent', type=Path, required=True, help='existing trusted output parent')
    parser.add_argument('--timeout', type=float, default=300)
    sub = parser.add_subparsers(dest='action', required=True)
    freeze_parser = sub.add_parser('freeze')
    freeze_parser.add_argument('--manifest', type=Path, required=True)
    freeze_parser.add_argument('--allow-uninitialized-gitlinks', action='store_true',
                               help='explicitly omit gitlink paths/commits; export their committed blob siblings only')
    run_parser = sub.add_parser('run')
    run_parser.add_argument('--corpus', type=Path, required=True)
    run_parser.add_argument('--builds', type=Path, required=True)
    args = parser.parse_args()
    require(sys.platform == 'linux', 'Linux only: wait4 RSS units and process groups')
    require(args.timeout > 0 and args.parent.is_dir(), 'need positive timeout and existing parent')
    root = Path(tempfile.mkdtemp(prefix='real-workflow-' + args.action + '-', dir=args.parent.resolve()))
    root.chmod(0o700)
    print(root, flush=True)
    try:
        dump(root / 'host.json', {'uname': list(os.uname()), 'loadavg_before': Path('/proc/loadavg').read_text(),
                                  'driver_sha256': sha(Path(__file__).resolve()), 'argv': sys.argv,
                                  'python': sys.version, 'started_unix_ns': time.time_ns()})
        commands = Commands(root, args.timeout)
        commands.run(['/usr/bin/git', '--version'], 'git-version')
        commands.run(['/usr/bin/df', '-T', str(root)], 'filesystem')
        (freeze if args.action == 'freeze' else run)(args, root, commands)
        (root / 'loadavg-after.txt').write_text(Path('/proc/loadavg').read_text())
        (root / 'SUCCESS').write_text('All declared comparisons passed.\n')
    except BaseException as e:
        (root / 'FAILED.txt').write_text(type(e).__name__ + ': ' + str(e) + '\n')
        raise


if __name__ == '__main__':
    main()
