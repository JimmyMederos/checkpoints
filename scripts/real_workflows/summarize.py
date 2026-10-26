#!/usr/bin/env python3
"""Summarize only complete three-round real-workflow receipts; no new runs."""
import argparse
from collections import defaultdict
import json
from pathlib import Path
import statistics

PHASES = {
    'init', 'initial-save', 'initial-clean-status', 'nochange-save',
    'nochange-clean-status', 'preserved-mtime-dirty-status',
    'preserved-mtime-edit-save', 'edited-clean-status', 'delete-add-dirty-status',
    'delete-add-save', 'final-clean-status', 'recover-initial', 'recover-edited',
    'recover-final',
}


def summarize(root):
    if not (root / 'SUCCESS').is_file() or (root / 'FAILED.txt').exists():
        raise ValueError('refusing incomplete or failed run')
    protocol = json.loads((root / 'protocol.json').read_text())
    if protocol['version'] != 1 or protocol['rounds'] != 3:
        raise ValueError('unsupported measurement protocol')
    corpus = json.loads((Path(protocol['source_corpus']) / 'corpus.json').read_text())
    builds = json.loads((root / 'builds.json').read_text())
    grouped = defaultdict(list)
    for line in (root / 'commands.jsonl').read_text().splitlines():
        row = json.loads(line)
        if row['exit_code'] != 0 or row['timed_out']:
            raise ValueError('failed command in completed run')
        context = row['context']
        if 'phase' in context:
            grouped[context['corpus'], context['build'], context['phase']].append(row)
    expected = {(c['name'], b['name'], phase) for c in corpus for b in builds for phase in PHASES}
    if set(grouped) != expected:
        raise ValueError('missing or unexpected corpus/build/phase')
    cases = []
    for c in corpus:
        for b in builds:
            sizes = []
            for n in range(1, 4):
                case = root / f"{c['name']}-{b['name']}-round{n}"
                for name in ['comparison-initial', 'comparison-edited', 'comparison-final',
                             'git-preserved', 'source-preserved']:
                    if json.loads((case / (name + '.json')).read_text())['equal'] is not True:
                        raise ValueError('a completed run contains a failed comparison')
                sizes.append(json.loads((case / 'sizes.json').read_text()))
            phases = {}
            for phase in sorted(PHASES):
                rows = grouped[c['name'], b['name'], phase]
                if len(rows) != 3 or {r['context']['round'] for r in rows} != {1, 2, 3}:
                    raise ValueError('phase lacks exactly three distinct rounds')
                wall = [r['wall_ns'] / 1e9 for r in rows]
                phases[phase] = {
                    'samples_seconds': wall,
                    'median_seconds': statistics.median(wall),
                    'min_seconds': min(wall), 'max_seconds': max(wall),
                    'peak_child_rss_mib': max(r['peak_rss_kib'] for r in rows) / 1024,
                    'samples_user_seconds': [r['user_seconds'] for r in rows],
                    'samples_system_seconds': [r['system_seconds'] for r in rows],
                    'samples_input_blocks': [r['input_blocks'] for r in rows],
                    'samples_output_blocks': [r['output_blocks'] for r in rows],
                }
            cases.append({'corpus': c, 'build': b, 'phases': phases, 'sizes_by_round': sizes})
    return {'run': str(root), 'protocol': protocol, 'cases': cases,
            'scope': 'Warm shared-host measurements; three samples, no tail-latency or cold-cache claim. '
                     'RSS is peak child usage, not aggregate concurrent process-tree memory.'}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('run', type=Path)
    args = parser.parse_args()
    try:
        print(json.dumps(summarize(args.run.resolve(strict=True)), indent=2))
    except (ValueError, KeyError, OSError) as error:
        parser.exit(1, f'{error}\n')
