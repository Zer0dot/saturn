#!/usr/bin/env python3
"""Conservative browser selection and source-bound actual-outcome accounting."""
import argparse
import ast
import hashlib
import json
from pathlib import Path
import re
import subprocess
import sys

PROFILES = {'full': 167, 'management': 41}
MANAGEMENT_PATHS = frozenset({
    'crates/saturn-app-client/src/production/management/' + name
    for name in ('avatar.rs', 'contract.rs', 'mod.rs', 'mutate.rs', 'tests.rs', 'view.rs')
} | {
    'scripts/ui-production-next16-management-runtime.cjs',
    'scripts/ui-production-configuration-runtime.cjs',
    'scripts/ui-production-configuration-integrations.cjs',
    'scripts/ui-production-configuration-management.cjs',
})
INFRASTRUCTURE_PATHS = frozenset({
    '.github/workflows/ui-runtime-browser.yml',
    'scripts/run-ui-runtime-smoke.py', 'scripts/test-ui-runtime-smoke.py',
    'scripts/ui-runtime-profile.py', 'scripts/test-ui-runtime-profile.py',
    'scripts/ui-production-runtime-smoke.cjs',
    'scripts/ui-runtime-profile.cjs', 'scripts/ui-runtime-profile.test.cjs',
})
ROOT_NAMES = (
    'one create and one composer',
    'completed assistant reply stays visible',
    'next16 management restores owned fixtures and the host route',
    'C1 configuration suite completes independently',
    'no uncaught browser error',
)
MANAGEMENT_ENTRIES = ('ui-production-next16-management-runtime.cjs', 'ui-production-configuration-runtime.cjs')


def inventory(root, read=None, entries=('ui-production-runtime-smoke.cjs',)):
    """Expand the finite shipped check syntax; reject unknown expressions."""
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
            suffix = re.fullmatch(r"suite \+ (" + literal + ')', expression)
            grouped = re.fullmatch(r"(" + literal + r")\+\(grouped\?(" + literal + r"):(" + literal + r")\)\+(" + literal + ')', expression)
            if suffix:
                choices = re.findall(r"\[('(?:[^'\\]|\\.)*'), require\(", source)
                assert choices, 'finite suite choices are required'
                names.extend(ast.literal_eval(choice) + ast.literal_eval(suffix[1]) for choice in choices)
            elif grouped:
                assert re.search(r"for\(const\[grouped,marker\]of \[\[false,'[^']+'\],\[true,'[^']+'\]\]\)", source), 'finite grouped choices are required'
                names.extend(ast.literal_eval(grouped[1]) + ast.literal_eval(grouped[index]) + ast.literal_eval(grouped[4]) for index in (3, 2))
            else:
                raise AssertionError('unresolved required check expression: ' + expression)
    assert len(names) == len(set(names)), 'duplicate required check names'
    return sorted(names), hashes


def make_manifest(root, profile, head, nonce):
    if sys.flags.optimize:
        raise AssertionError('canonical manifest validation requires unoptimized Python')
    assert profile in PROFILES, 'unknown browser profile'
    assert re.fullmatch(r'[0-9a-f]{40}', head), 'exact source head required'
    assert re.fullmatch(r'[0-9a-f]{32}', nonce), 'fresh run nonce required'
    all_names, hashes = inventory(root)
    assert len(all_names) == PROFILES['full'], 'full source registry changed; review the manifest'
    selected = all_names
    if profile == 'management':
        children, _ = inventory(root, entries=MANAGEMENT_ENTRIES)
        assert set(ROOT_NAMES) <= set(all_names), 'root fixture boundaries changed'
        selected = sorted([*children, *ROOT_NAMES])
    assert len(selected) == len(set(selected)) == PROFILES[profile], 'profile source registry changed'
    assert set(selected) <= set(all_names), 'profile names must belong to the full registry'
    return {'schema': 1, 'source_head': head, 'nonce': nonce, 'profile': profile,
            'expected_names': selected, 'not_selected': sorted(set(all_names) - set(selected)),
            'full_count': len(all_names), 'source_files': hashes}


def _require_canonical_manifest(manifest, root=None):
    if sys.flags.optimize:
        raise AssertionError('canonical manifest validation requires unoptimized Python')
    assert type(manifest) is dict, 'actual manifest object required'
    assert type(manifest.get('schema')) is int and manifest['schema'] == 1, 'manifest schema'
    assert type(manifest.get('full_count')) is int, 'manifest full count must be an integer'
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
    return {'profile': manifest['profile'], 'executed': len(rows), 'passed': len(rows),
            'not_selected': manifest['not_selected'], 'complete': True}


def inspect_completed_full(root, output, site, binary, *, head, run_id, run_attempt, primary_outcome):
    """Attest complete execution, not success; never substitutes for validate_results."""
    assert re.fullmatch(r'[1-9][0-9]*', run_id) and re.fullmatch(r'[1-9][0-9]*', run_attempt)
    assert primary_outcome in ('success', 'failure')
    def read(name):
        return json.loads((output / name).read_text())
    def digest(path):
        with path.open('rb') as stream:
            return hashlib.file_digest(stream, 'sha256').hexdigest()
    manifest, actual = read('run-manifest.json'), read('check-results.json')
    _require_canonical_manifest(manifest, root)
    assert manifest['profile'] == 'full' and manifest['source_head'] == head, 'current full source registry'
    identity_keys = ('schema', 'source_head', 'nonce', 'profile')
    launcher, browser = read('launcher-result.json'), read('browser.json')
    for receipt in (actual, launcher, browser):
        for key in identity_keys:
            assert type(receipt[key]) is type(manifest[key]) and receipt[key] == manifest[key], 'execution identity'
    assert actual['complete'] is True, 'incomplete actual ledger'
    rows = actual['checks']
    assert isinstance(rows, list)
    assert all(isinstance(row, dict) and isinstance(row.get('name'), str) and type(row.get('passed')) is bool for row in rows)
    names = [row['name'] for row in rows]
    assert len(names) == len(set(names)) and set(names) == set(manifest['expected_names']), 'incomplete full execution'
    failed = [row for row in rows if not row['passed']]
    assert all(not row.get('error') for row in rows if row['passed']), 'contradictory passing row'
    assert all(isinstance(row.get('error'), str) and row['error'] for row in failed), 'failed row evidence'
    failures = [{'name':row['name'], 'error':row['error']} for row in failed]
    assert actual['failures'] == failures, 'non-case lifecycle fault or contradictory failure ledger'
    assert isinstance(actual['errors'], list) and all(isinstance(error, str) for error in actual['errors'])
    assert browser['checks'] == rows and browser['failures'] == failures, 'browser snapshot disagreement'
    assert isinstance(browser['errors'], list) and browser['errors'] == actual['errors'], 'post-snapshot browser fault or error disagreement'
    boundary = actual.get('global_error_boundary_count')
    assert type(boundary) is int and 0 <= boundary == len(actual['errors']), 'post-global-check browser fault or missing boundary'
    assert type(browser.get('global_error_boundary_count')) is int and browser['global_error_boundary_count'] == boundary, 'browser boundary disagreement'
    global_error_row = next(row for row in rows if row['name'] == ROOT_NAMES[-1])
    assert global_error_row['passed'] is (not actual['errors']), 'global-error check contradicts retained browser errors'
    expected_code = int(bool(failed or actual['errors']))
    assert type(launcher['returncode']) is int and launcher['returncode'] == expected_code, 'unexplained process outcome'
    assert primary_outcome == ('failure' if expected_code else 'success'), 'step/process outcome disagreement'
    assert launcher['primary_fault'] is None and launcher['cleanup_faults'] == [], 'launcher fault'
    assert launcher['complete'] is (expected_code == 0), 'contradictory launcher verdict'
    assert not (output / 'browser-abort.json').exists(), 'aborted execution'
    launcher_progress, node_progress = read('launcher-progress.json'), read('browser-progress.json')
    for progress, phases in ((launcher_progress, ('setup', 'browser', 'cleanup', 'cleanup-provider-receipt', 'cleanup-runtime-log', 'cleanup-container')),
                              (node_progress, ('browser-setup', 'browser-final-cleanup', 'final-browser-evidence', 'final-dogfood-trace', 'final-context-close', 'final-browser-close'))):
        assert progress['active'] == [], 'unfinished execution phase'
        assert all(event['state'] in ('start', 'end') for event in progress['events']), 'aborted phase'
        for phase in phases:
            assert [event['state'] for event in progress['events'] if event['phase'] == phase] == ['start', 'end'], 'missing execution/cleanup phase'
    assert launcher_progress['active_phase'] is None
    browser_end = [event for event in launcher_progress['events'] if event['phase'] == 'browser' and event['state'] == 'end'][0]
    assert type(browser_end['returncode']) is int and browser_end['returncode'] == expected_code
    identity, build = read('identity.json'), read('runtime-build-receipt.json')
    assert identity['profile'] == 'full' and identity['nonce'] == manifest['nonce']
    assert identity['client_head'] == identity['runtime_head'] == build['source_head'] == head
    assert identity['runtime_build_receipt'] == build, 'embedded/current build receipt'
    assert build['run_id'] == run_id and build['run_attempt'] == run_attempt, 'current workflow attempt required'
    assert identity['runtime_binary_sha256'] == build['runtime_binary_sha256'] == digest(binary), 'same built runtime'
    exported, receipt = read('compiled-site-manifest.json'), read('compiled-site-receipt.json')
    assert exported['source_head'] == receipt['source_head'] == head and exported['source_tracked_clean'] is True
    assert identity['review_static_artifact'] == receipt, 'embedded/current static receipt'
    assert receipt['manifest']['name'] == 'compiled-site-manifest.json'
    assert receipt['manifest']['sha256'] == digest(output / 'compiled-site-manifest.json')
    assert exported['archive'] == receipt['archive'] and receipt['archive']['name'] == 'compiled-site.tar.gz'
    archive = output / 'compiled-site.tar.gz'
    assert receipt['archive']['bytes'] == archive.stat().st_size and receipt['archive']['sha256'] == digest(archive)
    files = {str(path.relative_to(site)):digest(path) for path in sorted(site.rglob('*')) if path.is_file()}
    assert files and 'index.html' in files
    assert identity['client_files'] == files == {name:item['sha256'] for name, item in exported['files'].items()}, 'same compiled/delivered static bytes'
    evidence = ('run-manifest.json', 'check-results.json', 'launcher-result.json', 'browser.json',
                'launcher-progress.json', 'browser-progress.json', 'identity.json', 'runtime-build-receipt.json',
                'compiled-site-manifest.json', 'compiled-site-receipt.json')
    return {'source_head':head, 'nonce':manifest['nonce'], 'profile':'full', 'run_id':run_id, 'run_attempt':run_attempt,
            'execution_complete':True, 'verdict':'FAILED' if expected_code else 'PASSED',
            'executed':len(rows), 'passed':len(rows)-len(failed), 'failed':len(failed), 'browser_errors':len(actual['errors']),
            'evidence_sha256':{name:digest(output / name) for name in evidence}}


def parse_changes(data):
    """Git --name-status -z, including BOTH sides of rename/copy records."""
    fields = data.split(b'\0')
    assert fields.pop() == b'', 'unterminated diff'
    paths = []
    while fields:
        status = fields.pop(0).decode('ascii')
        assert re.fullmatch(r'(?:[ADMT]|[RC]\d{1,3})', status), 'unknown diff status'
        if status[0] in 'RC':
            assert int(status[1:]) <= 100, 'invalid similarity score'
        count = 2 if status[0] in 'RC' else 1
        assert len(fields) >= count, 'truncated diff'
        for _ in range(count):
            name = fields.pop(0).decode('utf-8', errors='strict')
            assert name and not name.startswith('/') and '..' not in name.split('/'), 'invalid diff path'
            paths.append(name)
    return paths


def select_profile(paths, *, event='pull_request', requested='auto', verify=False):
    assert event in ('pull_request', 'workflow_dispatch'), 'unknown event'
    assert type(verify) is bool, 'invalid verification flag'
    assert requested in ('auto', 'full', 'management'), 'unknown requested profile'
    if event == 'workflow_dispatch':
        assert not (requested == 'management' and verify), 'focused manual run cannot verify itself'
        return {'profile': 'management' if requested == 'management' else 'full',
                'reason': 'explicit manual selection', 'verify_management': bool(verify)}
    assert requested == 'auto' and not verify, 'PR selection must use complete-diff policy'
    narrow = bool(paths) and all(path in MANAGEMENT_PATHS for path in paths)
    return {'profile': 'management' if narrow else 'full',
            'reason': 'complete literal management diff' if narrow else 'broad, unknown, mixed or unavailable diff',
            'verify_management': bool(paths and any(path in INFRASTRUCTURE_PATHS for path in paths))}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--event', required=True, choices=['pull_request', 'workflow_dispatch'])
    parser.add_argument('--event-path', type=Path, required=True)
    parser.add_argument('--root', type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--github-output', type=Path)
    args = parser.parse_args()
    event = json.loads(args.event_path.read_text())
    paths, fault = None, None
    if args.event == 'pull_request':
        try:
            base = event['pull_request']['base']['sha']
            assert re.fullmatch(r'[0-9a-f]{40}', base)
            paths = parse_changes(subprocess.check_output(
                ['git', 'diff', '--no-ext-diff', '--find-renames', '--find-copies', '--find-copies-harder', '-l0', '--name-status', '-z', base + '...HEAD'], cwd=args.root))
        except (KeyError, AssertionError, UnicodeError, subprocess.CalledProcessError) as error:
            fault = type(error).__name__
    inputs = event.get('inputs') or {}
    verify = inputs.get('verify_management', False)
    assert verify in (False, True, 'false', 'true'), 'invalid manual verification flag'
    choice = select_profile(paths, event=args.event, requested=inputs.get('profile', 'auto'), verify=verify in (True, 'true'))
    choice.update({'changed_paths': paths, 'diff_fault': fault})
    args.output.write_text(json.dumps(choice, indent=2) + '\n')
    if args.github_output:
        with args.github_output.open('a') as target:
            target.write(f"profile={choice['profile']}\nverify_management={str(choice['verify_management']).lower()}\n")
    print(json.dumps(choice))


if __name__ == '__main__':
    main()
