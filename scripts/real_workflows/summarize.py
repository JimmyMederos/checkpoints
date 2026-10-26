#!/usr/bin/env python3
"""Summarize complete receipts, keeping legacy outer and qualified inner RSS apart."""
import argparse
from collections import defaultdict
import json
import hashlib
import math
import re
from pathlib import Path
import statistics

PHASES = {
    'init', 'initial-save', 'initial-clean-status', 'nochange-save',
    'nochange-clean-status', 'preserved-mtime-dirty-status',
    'preserved-mtime-edit-save', 'edited-clean-status', 'delete-add-dirty-status',
    'delete-add-save', 'final-clean-status', 'recover-initial', 'recover-edited',
    'recover-final',
}


NAME = re.compile(r'[a-zA-Z0-9_-]+')
COMMIT = re.compile(r'(?:[0-9a-f]{40}|[0-9a-f]{64})')
SHA256 = re.compile(r'[0-9a-f]{64}')
SETUP_LABELS = {'git-version', 'filesystem', 'git-init', 'git-config', 'git-add',
                'git-commit', 'git-foreground-pack'}
SIZE_NAMES = {'source', 'store', 'recovered-initial', 'recovered-edited', 'recovered-final'}
RSS_SCOPE = ('Raw Linux wait4 ru_maxrss; includes inherited pre-exec Python memory. '
             'Not isolated post-exec CLI RSS or aggregate concurrent process-tree memory.')
INNER_RSS_SCOPE = ('Inner GNU time child ru_maxrss, with a small supervisor/cwd-launcher floor; '
                   'may include maxima from waited descendants, not aggregate concurrent '
                   'process-tree memory or a perfect exec-only allocation measurement.')


def require(condition, message):
    if not condition:
        raise ValueError(message)


def integer(value):
    return type(value) is int and value >= 0


def number(value):
    return type(value) in (int, float) and math.isfinite(value) and value >= 0


def validate_provenance(protocol, builds):
    # The external freeze directory may have moved or been removed. Only the
    # extraction retained with this run can describe the measured source.
    corpus = protocol['corpus_extraction']
    require(isinstance(corpus, list) and corpus, 'missing recorded corpus extraction')
    require(isinstance(builds, list) and builds, 'missing build declarations')
    for rows, label in [(corpus, 'corpus'), (builds, 'build')]:
        names = [row['name'] for row in rows]
        require(all(isinstance(name, str) and NAME.fullmatch(name) for name in names)
                and len(names) == len(set(names)), 'invalid or duplicate ' + label + ' names')
    for item in corpus:
        require(isinstance(item['commit'], str) and COMMIT.fullmatch(item['commit']),
                'invalid recorded corpus commit')
        extraction = item.get('extraction')
        if extraction is not None:
            require(extraction['commit'] == item['commit'], 'extraction commit differs from corpus')
            require(integer(extraction['entries']), 'invalid extracted entry count')
            for key in ['inventory_sha256', 'git_tree_sha256']:
                if key in extraction:
                    require(isinstance(extraction[key], str) and SHA256.fullmatch(extraction[key]),
                            'invalid extraction hash')
            if 'omitted_gitlinks' in extraction:
                omitted = extraction['omitted_gitlinks']
                require(isinstance(omitted, list), 'invalid gitlink omission inventory')
                require(extraction['gitlink_policy'] in {'strict-refusal', 'uninitialized-gitlinks-omitted'},
                        'unknown gitlink extraction policy')
                require(not omitted or extraction['gitlink_policy'] == 'uninitialized-gitlinks-omitted',
                        'gitlink omission contradicts strict policy')
                paths = [row['path'] for row in omitted]
                require(all(isinstance(path, str) and path and not path.startswith('/')
                            and all(part not in {'', '.', '..'} for part in path.split('/'))
                            for path in paths) and len(paths) == len(set(paths)),
                        'invalid or duplicate omitted gitlink paths')
                require(all(isinstance(row['commit'], str) and COMMIT.fullmatch(row['commit'])
                            for row in omitted), 'invalid omitted gitlink commit')
    for build in builds:
        require(isinstance(build['source_sha'], str) and COMMIT.fullmatch(build['source_sha']),
                'invalid declared build source SHA')
        require(build['profile'] in {'release', 'dist'}, 'invalid declared build profile')
        for key in ['ckpt', 'recover']:
            require(isinstance(build[key], str) and Path(build[key]).is_absolute(), 'invalid binary path')
            require(isinstance(build[key + '_sha256'], str) and SHA256.fullmatch(build[key + '_sha256']),
                    'invalid observed binary SHA256')
            require(integer(build[key + '_bytes']) and build[key + '_bytes'] > 0,
                    'invalid observed binary size')
    return corpus


def validate_supervisor(value):
    require(isinstance(value, dict) and isinstance(value.get('path'), str)
            and Path(value['path']).is_absolute(), 'invalid RSS supervisor path')
    require(isinstance(value.get('sha256'), str) and SHA256.fullmatch(value['sha256']),
            'invalid RSS supervisor hash')
    require(integer(value.get('bytes')) and value['bytes'] > 0, 'invalid RSS supervisor size')
    require(isinstance(value.get('version'), str) and value['version'].startswith('time (GNU Time) '),
            'invalid RSS supervisor version')


def validate_inner(row, protocol, root):
    value = row['rss_measurement']
    require(value['method'] == 'gnu-time-v1' and value['available'] is True,
            'missing qualified inner RSS measurement')
    require(integer(value['peak_rss_kib']) and value['child_exit_code'] == row['exit_code']
            and type(value['child_exit_code']) is int and row['outer_exit_code'] == 0
            and type(row['outer_exit_code']) is int, 'invalid inner RSS counters or exit')
    require(value['supervisor'] == protocol['rss_supervisor'], 'RSS supervisor provenance differs')
    path = value['raw_report']
    require(isinstance(path, str) and path and not Path(path).is_absolute()
            and all(part not in {'', '.', '..'} for part in path.split('/')),
            'invalid inner RSS raw report path')
    with (root / path).open('rb') as stream:
        raw = stream.read(4097)
    require(len(raw) <= 4096 and raw == ('real-workflow-time-v1 %d 0\n' % value['peak_rss_kib']).encode('ascii')
            and hashlib.sha256(raw).hexdigest() == value['raw_report_sha256'],
            'inner RSS raw report differs from receipt')
    require(isinstance(value['scope'], str) and value['scope'], 'missing inner RSS scope')


def validate_row(row):
    require(type(row['exit_code']) is int and row['exit_code'] == 0
            and row['timed_out'] is False, 'failed command in completed run')
    for key in ['wall_ns', 'peak_rss_kib', 'input_blocks', 'output_blocks']:
        require(integer(row[key]), 'invalid nonnegative integer metric: ' + key)
    for key in ['user_seconds', 'system_seconds']:
        require(number(row[key]), 'invalid finite nonnegative metric: ' + key)


def validate_comparison(value):
    require(value['equal'] is True and all(value[key] == [] for key in ['missing', 'extra', 'changed'])
            and integer(value['expected_entries'])
            and integer(value['actual_entries']) and value['actual_entries'] == value['expected_entries'],
            'a completed run contains a failed or inconsistent comparison')


def validate_sizes(value):
    require(set(value) == SIZE_NAMES, 'missing or unexpected recovered-version size inventory')
    for size in value.values():
        require(all(integer(size[key]) for key in ['logical_bytes', 'allocated_bytes', 'files', 'links']),
                'invalid retained size counter')


def summarize(root):
    if not (root / 'SUCCESS').is_file() or (root / 'FAILED.txt').exists():
        raise ValueError('refusing incomplete or failed run')
    protocol = json.loads((root / 'protocol.json').read_text())
    if type(protocol['version']) is not int or protocol['version'] not in {1, 2} or type(protocol['rounds']) is not int or protocol['rounds'] != 3:
        raise ValueError('unsupported measurement protocol')
    if protocol['version'] == 2:
        require(protocol['rss_method'] == 'gnu-time-v1', 'unsupported inner RSS method')
        validate_supervisor(protocol['rss_supervisor'])
    builds = json.loads((root / 'builds.json').read_text())
    corpus = validate_provenance(protocol, builds)
    grouped = defaultdict(list)
    for line in (root / 'commands.jsonl').read_text().splitlines():
        row = json.loads(line)
        validate_row(row)
        if protocol['version'] == 2:
            validate_inner(row, protocol, root)
        else:
            require('rss_measurement' not in row, 'inner RSS requires protocol v2')
        context = row['context']
        if 'phase' in context:
            require(type(context['round']) is int and context['round'] in {1, 2, 3}, 'invalid measured round')
            grouped[context['corpus'], context['build'], context['phase']].append(row)
        else:
            require(row['label'] in SETUP_LABELS, 'unclassified command would be dropped from summary')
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
                    validate_comparison(json.loads((case / (name + '.json')).read_text()))
                size = json.loads((case / 'sizes.json').read_text())
                validate_sizes(size)
                sizes.append(size)
            phases = {}
            for phase in sorted(PHASES):
                rows = grouped[c['name'], b['name'], phase]
                if len(rows) != 3 or {r['context']['round'] for r in rows} != {1, 2, 3}:
                    raise ValueError('phase lacks exactly three distinct rounds')
                rows.sort(key=lambda r: r['context']['round'])
                wall = [r['wall_ns'] / 1e9 for r in rows]
                phases[phase] = {
                    'sample_rounds': [r['context']['round'] for r in rows],
                    'samples_seconds': wall,
                    'median_seconds': statistics.median(wall),
                    'min_seconds': min(wall), 'max_seconds': max(wall),
                    # Legacy field name retained; the explicit scope prevents treating
                    # inherited pre-exec memory as measured CLI allocation.
                    'peak_child_rss_mib': max(r['peak_rss_kib'] for r in rows) / 1024,
                    'peak_child_rss_mib_scope': RSS_SCOPE,
                    'samples_user_seconds': [r['user_seconds'] for r in rows],
                    'samples_system_seconds': [r['system_seconds'] for r in rows],
                    'samples_input_blocks': [r['input_blocks'] for r in rows],
                    'samples_output_blocks': [r['output_blocks'] for r in rows],
                }
                if protocol['version'] == 2:
                    inner = [r['rss_measurement']['peak_rss_kib'] / 1024 for r in rows]
                    phases[phase].update(samples_inner_child_rss_mib=inner,
                                         peak_inner_child_rss_mib=max(inner),
                                         inner_child_rss_scope=INNER_RSS_SCOPE)
            cases.append({'corpus': c, 'build': b, 'phases': phases, 'sizes_by_round': sizes})
    return {'run': str(root), 'protocol': protocol, 'cases': cases,
            'build_provenance': 'Source SHA and profile are operator declarations. Binary SHA256 and size '
                                'are observations retained by the rehearsal; this summary performs no build reconstruction.',
            'scope': 'Warm shared-host measurements; three samples, no tail-latency or cold-cache claim. '
                     + RSS_SCOPE + (' ' + INNER_RSS_SCOPE if protocol['version'] == 2 else
                                    ' Legacy receipts are unqualified for CLI RSS.')}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('run', type=Path)
    args = parser.parse_args()
    try:
        print(json.dumps(summarize(args.run.resolve(strict=True)), indent=2))
    except (ValueError, KeyError, TypeError, OverflowError, OSError) as error:
        parser.exit(1, f'{error}\n')
