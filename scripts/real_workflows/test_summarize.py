#!/usr/bin/env python3
"""Retained summary controls; all inputs are tiny JSON receipts, no CLI runs."""
import importlib.util
import json
import hashlib
from pathlib import Path
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location('workflow_summary', Path(__file__).with_name('summarize.py'))
s = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(s)


class SummaryControls(unittest.TestCase):
    def write(self, name, value):
        (self.root / name).write_text(json.dumps(value) + '\n')

    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix='summary-controls-'))
        print('Evidence:', self.root, flush=True)
        self.external = self.root / 'external-freeze'
        self.external.mkdir()
        self.corpus = [{'name': 'tiny', 'repo': '/original/repo', 'commit': 'a' * 40,
                        'extraction': {'commit': 'a' * 40, 'entries': 2,
                                       'inventory_sha256': 'b' * 64,
                                       'git_tree_sha256': 'c' * 64,
                                       'gitlink_policy': 'uninitialized-gitlinks-omitted',
                                       'omitted_gitlinks': [{'path': 'submodules/example', 'commit': 'd' * 40}]}}]
        (self.external / 'corpus.json').write_text(json.dumps(self.corpus))
        self.protocol = {'version': 1, 'rounds': 3, 'source_corpus': str(self.external),
                         'corpus_extraction': self.corpus}
        self.builds = [{'name': 'baseline', 'source_sha': 'e' * 40, 'profile': 'release',
                        'ckpt': '/observed/ckpt', 'recover': '/observed/recover',
                        'ckpt_sha256': 'f' * 64, 'recover_sha256': '1' * 64,
                        'ckpt_bytes': 100, 'recover_bytes': 50}]
        self.write('protocol.json', self.protocol)
        self.write('builds.json', self.builds)
        (self.root / 'SUCCESS').write_text('control\n')
        self.rows = []
        for n in range(1, 4):
            case = self.root / ('tiny-baseline-round%d' % n)
            case.mkdir()
            for name in ['comparison-initial', 'comparison-edited', 'comparison-final',
                         'git-preserved', 'source-preserved']:
                (case / (name + '.json')).write_text(json.dumps(dict(equal=True, missing=[], extra=[],
                    changed=[], expected_entries=2, actual_entries=2)))
            size = {name: dict(logical_bytes=1, allocated_bytes=512, files=1, links=0)
                    for name in s.SIZE_NAMES}
            (case / 'sizes.json').write_text(json.dumps(size))
            for phase in sorted(s.PHASES):
                self.rows.append({'context': {'corpus': 'tiny', 'build': 'baseline', 'round': n, 'phase': phase},
                    'label': phase, 'exit_code': 0, 'timed_out': False, 'wall_ns': n * 1000000000,
                    'peak_rss_kib': 1024, 'user_seconds': 0.1, 'system_seconds': 0.1,
                    'input_blocks': 0, 'output_blocks': 0})
        self.save_rows()

    def save_rows(self):
        (self.root / 'commands.jsonl').write_text(''.join(json.dumps(row) + '\n' for row in self.rows))

    def test_complete_summary_preserves_all_phases_versions_and_rounds(self):
        self.rows.reverse()
        self.save_rows()
        result = s.summarize(self.root)
        phases = result['cases'][0]['phases']
        self.assertEqual(set(phases), s.PHASES)
        self.assertEqual({p for p in phases if p.startswith('recover-')},
                         {'recover-initial', 'recover-edited', 'recover-final'})
        self.assertEqual(phases['nochange-save']['sample_rounds'], [1, 2, 3])
        self.assertEqual(phases['nochange-save']['samples_seconds'], [1, 2, 3])
        self.assertEqual(phases['nochange-save']['median_seconds'], 2)
        self.assertEqual(phases['nochange-save']['peak_child_rss_mib'], 1)
        self.assertIn('inherited pre-exec', phases['nochange-save']['peak_child_rss_mib_scope'])
        self.assertIn('Not isolated post-exec CLI RSS', result['scope'])
        self.assertEqual(result['cases'][0]['build'], self.builds[0])
        self.assertIn('operator declarations', result['build_provenance'])

    def qualify_inner_rows(self):
        supervisor = dict(path='/usr/bin/time', sha256='2' * 64, bytes=27232,
                          version='time (GNU Time) 1.9')
        self.protocol.update(version=2, rss_method='gnu-time-v1', rss_supervisor=supervisor)
        self.write('protocol.json', self.protocol)
        for n, row in enumerate(self.rows):
            raw = b'real-workflow-time-v1 2048 0\n'
            path = 'inner-%d.time' % n
            (self.root / path).write_bytes(raw)
            row.update(outer_exit_code=0, rss_measurement=dict(method='gnu-time-v1', available=True,
                       peak_rss_kib=2048, child_exit_code=0, supervisor=supervisor,
                       raw_report=path, raw_report_sha256=hashlib.sha256(raw).hexdigest(),
                       scope=s.INNER_RSS_SCOPE))
        self.save_rows()

    def test_v2_keeps_outer_and_inner_separate_and_rejects_tampered_report(self):
        self.qualify_inner_rows()
        result = s.summarize(self.root)
        phase = result['cases'][0]['phases']['initial-save']
        self.assertEqual(phase['peak_child_rss_mib'], 1)
        self.assertEqual(phase['samples_inner_child_rss_mib'], [2, 2, 2])
        self.assertEqual(phase['peak_inner_child_rss_mib'], 2)
        self.assertIn('small supervisor', phase['inner_child_rss_scope'])
        (self.root / self.rows[0]['rss_measurement']['raw_report']).write_text('real-workflow-time-v1 9999 0\n')
        with self.assertRaisesRegex(ValueError, 'raw report differs'):
            s.summarize(self.root)

    def test_v2_unavailable_mixed_or_mismatched_supervisor_measurement_refuses(self):
        self.qualify_inner_rows()
        original = json.loads(json.dumps(self.rows[0]))
        for field, value in [('available', False), ('peak_rss_kib', True),
                             ('child_exit_code', True), ('supervisor', {}), ('raw_report', '../outside')]:
            self.rows[0] = json.loads(json.dumps(original))
            self.rows[0]['rss_measurement'][field] = value
            self.save_rows()
            with self.assertRaises(ValueError):
                s.summarize(self.root)
        self.rows[0] = original
        self.rows[0].pop('rss_measurement')
        self.save_rows()
        with self.assertRaises(KeyError):
            s.summarize(self.root)

    def test_external_corpus_change_or_removal_cannot_change_recorded_provenance(self):
        changed = [{**self.corpus[0], 'commit': '9' * 40}]
        path = self.external / 'corpus.json'
        path.write_text(json.dumps(changed))
        self.assertEqual(s.summarize(self.root)['cases'][0]['corpus'], self.corpus[0])
        path.unlink()
        self.external.rmdir()
        self.assertEqual(s.summarize(self.root)['cases'][0]['corpus'], self.corpus[0])

    def test_invalid_or_duplicate_provenance_and_inconsistent_extraction_refuse(self):
        variants = []
        for mutation in ['duplicate', 'mismatch', 'missing']:
            protocol = json.loads(json.dumps(self.protocol))
            if mutation == 'duplicate':
                protocol['corpus_extraction'].append(protocol['corpus_extraction'][0])
            elif mutation == 'mismatch':
                protocol['corpus_extraction'][0]['extraction']['commit'] = '9' * 40
            else:
                protocol.pop('corpus_extraction')
            variants.append(protocol)
        for protocol in variants:
            self.write('protocol.json', protocol)
            with self.assertRaises((ValueError, KeyError)):
                s.summarize(self.root)

    def test_missing_or_malformed_binary_hash_declarations_refuse(self):
        for field, value in [('source_sha', 'bad'), ('ckpt_sha256', 'bad'),
                             ('recover_sha256', ''), ('ckpt_bytes', -1), ('recover_bytes', True)]:
            builds = json.loads(json.dumps(self.builds))
            builds[0][field] = value
            self.write('builds.json', builds)
            with self.assertRaises(ValueError):
                s.summarize(self.root)
        self.write('builds.json', self.builds * 2)
        with self.assertRaises(ValueError):
            s.summarize(self.root)

    def test_negative_nonfinite_or_boolean_metrics_refuse(self):
        original = dict(self.rows[0])
        for field, value in [('wall_ns', -1), ('wall_ns', True), ('peak_rss_kib', -1),
                             ('input_blocks', 1.5), ('output_blocks', -1),
                             ('user_seconds', float('nan')), ('system_seconds', float('inf'))]:
            self.rows[0] = {**original, field: value}
            self.save_rows()
            with self.assertRaises(ValueError):
                s.summarize(self.root)

    def test_missing_phase_or_duplicate_round_or_unclassified_command_refuse(self):
        original = json.loads(json.dumps(self.rows))
        self.rows.pop(next(n for n, row in enumerate(self.rows) if row['context']['phase'] == 'recover-edited'))
        self.save_rows()
        with self.assertRaises(ValueError):
            s.summarize(self.root)
        self.rows = json.loads(json.dumps(original))
        self.rows[0]['context']['round'] = 2
        self.save_rows()
        with self.assertRaises(ValueError):
            s.summarize(self.root)
        self.rows = json.loads(json.dumps(original))
        self.rows.append({**self.rows[0], 'context': {}, 'label': 'save'})
        self.save_rows()
        with self.assertRaisesRegex(ValueError, 'unclassified command'):
            s.summarize(self.root)

    def test_failed_marker_or_contradictory_recovery_or_missing_version_sizes_refuse(self):
        failure = self.root / 'FAILED.txt'
        failure.write_text('failure\n')
        with self.assertRaises(ValueError):
            s.summarize(self.root)
        failure.unlink()
        path = self.root / 'tiny-baseline-round2/comparison-edited.json'
        original = path.read_text()
        value = json.loads(original)
        value['missing'] = ['lost-file']
        path.write_text(json.dumps(value))
        with self.assertRaises(ValueError):
            s.summarize(self.root)
        path.write_text(original)
        path = self.root / 'tiny-baseline-round3/sizes.json'
        sizes = json.loads(path.read_text())
        sizes.pop('recovered-edited')
        path.write_text(json.dumps(sizes))
        with self.assertRaises(ValueError):
            s.summarize(self.root)


if __name__ == '__main__':
    unittest.main(verbosity=2)
