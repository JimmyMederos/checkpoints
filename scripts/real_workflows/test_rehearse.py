#!/usr/bin/env python3
"""Focused controls; CKPT_REAL_BIN/RECOVER_REAL_BIN enables three-round CLI smoke."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

SPEC = importlib.util.spec_from_file_location('rehearse', Path(__file__).with_name('rehearse.py'))
r = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(r)


class RehearsalControls(unittest.TestCase):
    def setUp(self):
        # Retain evidence, including on failure; no TemporaryDirectory cleanup.
        self.root = Path(tempfile.mkdtemp(prefix='real-workflow-controls-'))
        print('Evidence:', self.root, flush=True)
        self.commands = r.Commands(self.root, 10)

    def git(self, repo, *args):
        return self.commands.run(r.git(repo, *args), 'fixture-git')

    def repo(self):
        repo = self.root / 'original'
        repo.mkdir()
        self.git(repo, 'init', '-q')
        for key, val in [('user.name', 'Control'), ('user.email', 'control@example.invalid'),
                         ('core.hooksPath', '/dev/null'), ('commit.gpgsign', 'false')]:
            self.git(repo, 'config', key, val)
        (repo / 'a.txt').write_bytes(b'original bytes\n')
        (repo / 'b.txt').write_bytes(b'second tracked file\n')
        (repo / '.gitattributes').write_text('a.txt export-ignore\nb.txt export-subst\n')
        (repo / '.ckptignore').write_text('original-policy/\n')
        os.symlink('a.txt', repo / 'link')
        (repo / 'exec').write_bytes(b'#!/bin/sh\nexit 0\n')
        (repo / 'exec').chmod(0o755)
        self.git(repo, 'add', '--all')
        self.git(repo, 'commit', '-qm', 'Frozen fixture')
        commit = self.git(repo, 'rev-parse', 'HEAD').decode().strip()
        (repo / 'a.txt').write_bytes(b'dirty original must not export\n')
        (repo / 'untracked.txt').write_bytes(b'untracked original must not export\n')
        return repo, commit

    def test_export_bypasses_attributes_and_dirty_tree_and_preserves_original(self):
        repo, commit = self.repo()
        original = r.inventory(repo)
        exported = self.root / 'export' / 'tree'
        exported.parent.mkdir()
        r.export_tree(repo, commit, exported, self.commands)
        self.assertEqual((exported / 'a.txt').read_bytes(), b'original bytes\n')
        self.assertFalse((exported / 'untracked.txt').exists())
        self.assertEqual(os.readlink(exported / 'link'), 'a.txt')
        self.assertEqual((exported / 'exec').stat().st_mode & 0o777, 0o755)
        self.assertNotEqual((exported / 'b.txt').stat().st_ino, (repo / 'b.txt').stat().st_ino)
        self.assertEqual(r.inventory(repo), original)

    def test_gitlinks_refuse_by_default_and_explicit_omission_retains_exact_commit(self):
        repo, commit = self.repo()
        self.git(repo, 'update-index', '--add', '--cacheinfo', '160000,' + commit + ',submodules/example')
        self.git(repo, 'commit', '-qm', 'Add deliberately uninitialized gitlink')
        revision = self.git(repo, 'rev-parse', 'HEAD').decode().strip()
        before = r.inventory(repo)
        refused = self.root / 'refused'
        refused.mkdir()
        with self.assertRaisesRegex(RuntimeError, 'gitlinks refuse by default'):
            r.export_tree(repo, revision, refused / 'tree', self.commands)
        omitted = [{'path': 'submodules/example', 'commit': commit}]
        self.assertEqual(json.loads((refused / 'gitlink-policy.json').read_text())['omitted_gitlinks'], omitted)
        allowed = self.root / 'allowed'
        allowed.mkdir()
        r.export_tree(repo, revision, allowed / 'tree', self.commands, allow_uninitialized_gitlinks=True)
        declaration = json.loads((allowed / 'export.json').read_text())
        self.assertEqual(declaration['gitlink_policy'], 'uninitialized-gitlinks-omitted')
        self.assertEqual(declaration['omitted_gitlinks'], omitted)
        self.assertFalse((allowed / 'tree/submodules/example').exists())
        self.assertEqual((allowed / 'tree/a.txt').read_bytes(), b'original bytes\n')
        self.assertEqual(r.inventory(repo), before)

    def test_baseline_disables_automatic_maintenance_before_writes_and_packs_foreground(self):
        repo, _ = self.repo()
        for key, value in [('gc.auto', '1'), ('gc.autoDetach', 'true'), ('maintenance.auto', 'true')]:
            self.git(repo, 'config', key, value)
        for n in range(700):
            (repo / ('many-%04d.txt' % n)).write_text('unique retained blob %d\n' % n)
        r.prepare_git_baseline(repo, self.commands)
        self.assertEqual(self.git(repo, 'config', '--get', 'gc.auto').strip(), b'0')
        self.assertEqual(self.git(repo, 'config', '--get', 'gc.autoDetach').strip(), b'false')
        self.assertEqual(self.git(repo, 'config', '--get', 'maintenance.auto').strip(), b'false')
        count = self.git(repo, 'count-objects', '-v').decode()
        self.assertIn('count: 0\n', count)
        self.assertTrue(list((repo / '.git/objects/pack').glob('*.pack')))
        self.assertFalse((repo / '.git/gc.pid').exists())
        before = r.inventory(repo / '.git')
        self.git(repo, 'status', '--porcelain')
        self.assertEqual(r.inventory(repo / '.git'), before)
        rows = [json.loads(line) for line in (self.root / 'commands.jsonl').read_text().splitlines()]
        packing = [row for row in rows if row['label'] == 'git-foreground-pack']
        self.assertEqual(len(packing), 1)
        self.assertIn('--no-detach', packing[0]['argv'])

    def test_inventory_detects_bytes_mode_links_missing_and_extra_without_following(self):
        tree = self.root / 'tree'
        tree.mkdir()
        (tree / 'file').write_bytes(b'A')
        os.symlink('/not/a/real/target', tree / 'link')
        expected = r.inventory(tree)
        self.assertEqual(expected['link'], {'kind': 'link', 'target': '/not/a/real/target'})
        (tree / 'file').write_bytes(b'B')
        (tree / 'file').chmod(0o640)
        (tree / 'link').unlink()
        (tree / 'extra').write_text('extra')
        with self.assertRaisesRegex(RuntimeError, 'inventory mismatch'):
            r.compare(expected, r.inventory(tree), self.root / 'comparison.json')
        report = json.loads((self.root / 'comparison.json').read_text())
        self.assertEqual(report['missing'], ['link'])
        self.assertEqual(report['extra'], ['extra'])
        self.assertEqual(report['changed'], ['file'])

    def test_nonzero_keeps_logs_and_measured_exit(self):
        with self.assertRaisesRegex(RuntimeError, 'command failed'):
            self.commands.run(['/bin/sh', '-c', 'echo diagnostic >&2; exit 7'], 'nonzero')
        failed = json.loads((self.commands.logs / '0001-nonzero.receipt.json').read_text())
        self.assertEqual(failed['exit_code'], 7)
        self.assertEqual(failed['rss_measurement']['child_exit_code'], 7)
        self.assertTrue(failed['rss_measurement']['available'])
        self.assertIn('diagnostic', (self.commands.logs / '0001-nonzero.stderr').read_text())

    def test_wait4_rss_is_per_command_not_previous_child_maximum(self):
        self.commands.run([sys.executable, '-c', 'x=bytearray(96*1024*1024); print(len(x))'], 'large')
        self.commands.run([sys.executable, '-c', 'print("small")'], 'small')
        large = json.loads((self.commands.logs / '0001-large.receipt.json').read_text())
        small = json.loads((self.commands.logs / '0002-small.receipt.json').read_text())
        self.assertGreater(large['rss_measurement']['peak_rss_kib'],
                           small['rss_measurement']['peak_rss_kib'] * 2)

    def test_inflated_parent_does_not_become_inner_child_rss(self):
        self.commands.run(['/bin/true'], 'before')
        inflated = bytearray(64 * 1024 * 1024)
        self.commands.run(['/bin/true'], 'inflated')
        self.commands.run([sys.executable, '-c', 'x=bytearray(96*1024*1024); print(len(x))'], 'allocated')
        rows = [json.loads((self.commands.logs / name).read_text()) for name in
                ['0001-before.receipt.json', '0002-inflated.receipt.json', '0003-allocated.receipt.json']]
        before, after, allocated = rows
        self.assertEqual(len(inflated), 64 * 1024 * 1024)
        self.assertGreater(after['peak_rss_kib'], before['peak_rss_kib'] + 48 * 1024)
        self.assertLess(after['rss_measurement']['peak_rss_kib'], 16 * 1024)
        self.assertLess(abs(after['rss_measurement']['peak_rss_kib'] -
                            before['rss_measurement']['peak_rss_kib']), 8 * 1024)
        self.assertGreater(allocated['rss_measurement']['peak_rss_kib'], 96 * 1024)
        self.assertEqual(self.commands.env['LC_ALL'], 'C')
        self.assertEqual(after['rss_measurement']['supervisor'],
                         json.loads((self.root / 'rss-supervisor.json').read_text()))

    def test_signal_exit_is_distinct_from_same_number_normal_exit(self):
        for label, code, expected, outer in [('normal', 'exit 143', 143, 143),
                                             ('signal', 'kill -TERM $$', -15, 143)]:
            with self.assertRaisesRegex(RuntimeError, 'command failed'):
                self.commands.run(['/bin/sh', '-c', code], label)
            row = json.loads((self.commands.logs / ('%04d-' % self.commands.counter + label + '.receipt.json')).read_text())
            self.assertEqual(row['exit_code'], expected)
            self.assertEqual(row['outer_exit_code'], outer)
            self.assertEqual(row['rss_measurement']['child_exit_code'], expected)
            self.assertTrue(row['rss_measurement']['available'])

    def test_timeout_kills_owned_grandchild_and_reaps_leader_in_isolated_subreaper(self):
        # Subreaper applies only to this disposable helper, never the test runner.
        helper = self.root / 'subreaper.py'
        helper.write_text(textwrap.dedent("""
            import ctypes, importlib.util, json, os, pathlib, sys, time
            assert ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) == 0
            spec = importlib.util.spec_from_file_location('runner', sys.argv[1])
            r = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(r)
            root = pathlib.Path(sys.argv[2])
            root.mkdir()
            mode = sys.argv[3]
            c = r.Commands(root, 0.3 if mode == 'timeout' else 10)
            code = ('import os,pathlib,sys,time; p=os.fork(); print(os.getpid(),flush=True); '
                    'pathlib.Path(sys.argv[1]+str(os.getpid())).write_text("ready"); time.sleep(30)')
            if mode == 'interrupt':
                def interrupted_wait(pid, options):
                    deadline = time.monotonic() + 3
                    while len(list(root.glob('ready-*'))) != 2 and time.monotonic() < deadline:
                        time.sleep(0.01)
                    assert len(list(root.glob('ready-*'))) == 2
                    raise KeyboardInterrupt()
                os.wait4 = interrupted_wait
            try:
                c.run([sys.executable, '-c', code, str(root / 'ready-')], 'owned-timeout')
                raise AssertionError('deadline did not fire')
            except RuntimeError as error:
                assert mode == 'timeout' and 'command failed' in str(error)
            except KeyboardInterrupt:
                assert mode == 'interrupt'
            row = json.loads((c.logs / '0001-owned-timeout.receipt.json').read_text())
            if mode == 'timeout':
                assert row['timed_out'] and row['exit_code'] == -9
            else:
                assert row['error_type'] == 'KeyboardInterrupt'
            assert row['rss_measurement']['available'] is False
            assert row['rss_measurement']['peak_rss_kib'] is None
            pids = {int(p) for p in (c.logs / '0001-owned-timeout.stdout').read_text().split()}
            assert len(pids) == 2
            reaped = set()
            deadline = time.monotonic() + 3
            while time.monotonic() < deadline:
                try:
                    pid, status = os.waitpid(-1, os.WNOHANG)
                except ChildProcessError:
                    break
                if pid:
                    assert os.waitstatus_to_exitcode(status) == -9
                    reaped.add(pid)
                else:
                    time.sleep(0.01)
            assert reaped == pids, (reaped, pids)
            for pid in pids:
                assert not pathlib.Path('/proc', str(pid)).exists()
            (root / 'reaped.json').write_text(json.dumps(sorted(reaped)))
        """))
        for mode in ['timeout', 'interrupt']:
            result = subprocess.run([sys.executable, str(helper), str(Path(r.__file__).resolve()),
                                     str(self.root / ('isolated-' + mode)), mode],
                                    capture_output=True, text=True, timeout=10)
            (self.root / (mode + '-subreaper.stdout')).write_text(result.stdout)
            (self.root / (mode + '-subreaper.stderr')).write_text(result.stderr)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_supervisor_identity_and_malformed_reports_refuse(self):
        report = self.root / 'invalid.time'
        for raw in ['x' * 4097, 'real-workflow-time-v1 20 1\n',
                    'unexpected diagnostic\nreal-workflow-time-v1 20 0\n',
                    'Command terminated by signal 15\nreal-workflow-time-v1 20 0\n']:
            report.write_text(raw)
            with self.assertRaises(RuntimeError):
                self.commands.memory.measurement(report, 0, False)
        with mock.patch.object(r, 'sha', return_value='changed'):
            with self.assertRaisesRegex(RuntimeError, 'RSS supervisor binary changed'):
                self.commands.run(['/bin/true'], 'changed-supervisor')
        self.assertFalse((self.commands.logs / '0001-changed-supervisor.stdout').exists())

    def test_status_negative_control_rejects_false_clean_or_wrong_counts(self):
        value = {'verdict': 'ok', 'vcs': {'kind': 'git'},
                 'policy': {'source': 'tree', 'patterns': 1},
                 'saved': {'state': 'saved'}}
        with self.assertRaisesRegex(RuntimeError, 'wrong saved verdict'):
            r.status_check(value, 'unsaved', {'modified': 1})
        value['saved'] = {'state': 'unsaved', 'modified': 0}
        with self.assertRaisesRegex(RuntimeError, 'wrong change counts'):
            r.status_check(value, 'unsaved', {'modified': 1})

    @unittest.skipUnless(os.environ.get('CKPT_REAL_BIN') and os.environ.get('RECOVER_REAL_BIN'),
                         'supply immutable real release binary pair for CLI smoke')
    def test_three_round_real_cli_smoke(self):
        repo, commit = self.repo()
        before = r.inventory(repo)
        manifest = self.root / 'manifest.json'
        r.dump(manifest, [{'name': 'tiny', 'repo': str(repo), 'commit': commit}])
        script = Path(__file__).with_name('rehearse.py')
        def invoke(*args):
            result = subprocess.run([sys.executable, str(script), '--parent', str(self.root), *args],
                                    capture_output=True, text=True, timeout=120)
            (self.root / ('invocation-' + args[0] + '.stdout')).write_text(result.stdout)
            (self.root / ('invocation-' + args[0] + '.stderr')).write_text(result.stderr)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return Path(result.stdout.splitlines()[0])
        corpus = invoke('freeze', '--manifest', str(manifest))
        builds = self.root / 'builds.json'
        r.dump(builds, [{'name': 'control', 'ckpt': os.environ['CKPT_REAL_BIN'],
                         'recover': os.environ['RECOVER_REAL_BIN'],
                         'source_sha': os.environ['REAL_SOURCE_SHA'], 'profile': 'release'}])
        run = invoke('run', '--corpus', str(corpus), '--builds', str(builds))
        self.assertTrue((run / 'SUCCESS').is_file())
        self.assertEqual(len(list(run.glob('tiny-control-round*/comparison-*.json'))), 9)
        self.assertEqual(r.inventory(repo), before)


if __name__ == '__main__':
    unittest.main(verbosity=2)
