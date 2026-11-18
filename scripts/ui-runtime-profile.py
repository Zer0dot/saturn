#!/usr/bin/env python3
"""Source-bound accounting for the focused management browser checks."""
import ast
import hashlib
from pathlib import Path
import re
import sys

CHECK_COUNT = 41
ROOT_NAMES = (
    'one create and one composer',
    'completed assistant reply stays visible',
    'next16 management restores owned fixtures and the host route',
    'C1 configuration suite completes independently',
    'no uncaught browser error',
)
MANAGEMENT_ENTRIES = ('ui-production-next16-management-runtime.cjs', 'ui-production-configuration-runtime.cjs')
ASK_NAMES = (
    'human Ask snapshots active public context without interrupting the receiver',
    'Continue here retains the frozen side history without listing a fork',
    'explicit promotion creates one persistent same-level conversation',
    'agent Ask supports local continuation without another callback to its asker',
    'Ask lifecycle has no uncaught browser error',
)
CONTROLS_NAMES = (
    'ordinary refusal resolves only its callback with the exact legacy decline',
    'minimize keeps the pending callback and draft then restores the same request for an answer',
    'a restored ordinary request can still be explicitly refused',
    'live latest tool descriptions replace upward with ellipsis while the request stays minimized',
    'reduced motion shows the static latest tool fallback',
    'request controls lifecycle has no uncaught browser error',
)
CANVAS_NAMES = (
    'the built client boots at its canvas path and keeps API, events and socket there',
    'a chat started at the canvas path runs in that canvas only',
    'the root canvas still boots on root paths and never sees the canvas chat',
    'a signed-in non-member sees the not-member message',
    'canvas client lifecycle has no uncaught browser error',
)
PROFILE_ENTRIES = {'management': 'ui-production-runtime-smoke.cjs',
                   'asks': 'ui-production-asks-runtime.cjs',
                   'controls': 'ui-production-controls-runtime.cjs',
                   'canvas': 'ui-production-canvas-runtime.cjs'}


def inventory(root, read=None, entries=('ui-production-runtime-smoke.cjs',)):
    """Read literal focused checks and their local require dependency closure."""
    read = read or (lambda path: path.read_text())
    root = root.resolve()
    pending = [root / 'scripts' / name for name in entries]
    seen, names, hashes = set(), [], {}
    literal = r"'(?:[^'\\]|\\.)*'"
    while pending:
        path = pending.pop().resolve()
        if path in seen:
            continue
        seen.add(path)
        source = read(path)
        hashes[path.relative_to(root).as_posix()] = hashlib.sha256(source.encode()).hexdigest()
        for dep in re.findall(r"require\('([^']+\.cjs)'\)", source):
            if dep.startswith('.'):
                pending.append((path.parent / dep).resolve())
        for match in re.finditer(r"(?<![.\w])(?:check|runCase)\(\s*(" + literal + r")\s*,", source):
            names.append(ast.literal_eval(match.group(1)))
        for expression in re.findall(r"(?<![.\w])(?:check|runCase)\(([^\n]*?),\s*async", source):
            expression = expression.strip()
            if re.fullmatch(literal, expression) or expression == 'label':
                continue
            raise AssertionError('unresolved required check expression: ' + expression)
    assert len(names) == len(set(names)), 'duplicate required check names'
    return sorted(names), hashes


def make_manifest(root, profile, head, nonce):
    if sys.flags.optimize:
        raise AssertionError('canonical manifest validation requires unoptimized Python')
    assert profile in PROFILE_ENTRIES, 'unknown browser profile'
    assert re.fullmatch(r'[0-9a-f]{40}', head), 'exact source head required'
    assert re.fullmatch(r'[0-9a-f]{32}', nonce), 'fresh run nonce required'
    names, hashes = inventory(root, entries=(PROFILE_ENTRIES[profile],))
    if profile == 'management':
        children, _ = inventory(root, entries=MANAGEMENT_ENTRIES)
        expected = sorted([*children, *ROOT_NAMES])
        assert len(expected) == len(set(expected)) == CHECK_COUNT, 'management source registry changed'
    else:
        expected = sorted({'asks': ASK_NAMES, 'controls': CONTROLS_NAMES, 'canvas': CANVAS_NAMES}[profile])
    assert names == expected, 'browser source registry must contain only ' + profile + ' checks'
    return {'schema': 1, 'source_head': head, 'nonce': nonce, 'profile': profile,
            'expected_names': expected, 'source_files': hashes}


def _require_canonical_manifest(manifest, root=None):
    if sys.flags.optimize:
        raise AssertionError('canonical manifest validation requires unoptimized Python')
    assert type(manifest) is dict, 'actual manifest object required'
    assert type(manifest.get('schema')) is int and manifest['schema'] == 1, 'manifest schema'
    canonical = make_manifest(root or Path(__file__).resolve().parents[1], manifest['profile'],
                              manifest['source_head'], manifest['nonce'])
    assert manifest == canonical, 'manifest does not match current source registry'


def validate_results(manifest, result):
    _require_canonical_manifest(manifest)
    assert isinstance(result, dict), 'missing or malformed actual browser results'
    for key in ('schema', 'source_head', 'nonce', 'profile'):
        assert type(result.get(key)) is type(manifest[key]) and result.get(key) == manifest[key], 'stale or mismatched results: ' + key
    assert result.get('complete') is True, 'browser lifecycle did not complete'
    rows = result.get('checks')
    assert isinstance(rows, list), 'actual checks must be a list'
    names = []
    for row in rows:
        assert isinstance(row, dict) and isinstance(row.get('name'), str), 'malformed check'
        assert type(row.get('passed')) is bool, 'non-boolean check outcome'
        assert not row.get('error'), 'check retained an error'
        names.append(row['name'])
    assert len(names) == len(set(names)), 'duplicate actual checks'
    assert set(names) == set(manifest['expected_names']), 'missing or unexpected actual checks'
    assert all(row['passed'] for row in rows), 'selected check failed'
    assert result.get('failures') == [] and result.get('errors') == [], 'browser or cleanup faults'
    return {'profile': manifest['profile'], 'executed': len(rows), 'passed': len(rows), 'complete': True}
