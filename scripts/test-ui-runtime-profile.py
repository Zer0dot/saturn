#!/usr/bin/env python3
"""Cheap source-registry and actual-ledger negative controls."""
import copy
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('profile_policy', Path(__file__).with_name('ui-runtime-profile.py'))
policy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(policy)
ROOT = Path(__file__).resolve().parents[1]
HEAD, NONCE = 'a' * 40, 'b' * 32
ENTRY = 'scripts/ui-production-next16-management-runtime.cjs'


class ManifestTest(unittest.TestCase):
    def fixture(self, profile='management'):
        manifest = policy.make_manifest(ROOT, profile, HEAD, NONCE)
        result = {key:manifest[key] for key in ('schema','source_head','nonce','profile')}
        result.update(complete=True, failures=[], errors=[], checks=[
            {'name':name, 'passed':True} for name in manifest['expected_names']])
        return manifest, result

    def test_ask_profile_contains_only_its_focused_source_checks(self):
        manifest, result = self.fixture('asks')
        self.assertEqual(manifest['expected_names'], sorted(policy.ASK_NAMES))
        self.assertEqual(len(manifest['expected_names']), 5)
        self.assertEqual(policy.validate_results(manifest, result)['executed'], 5)
        self.assertIn('scripts/ui-production-asks-runtime.cjs', manifest['source_files'])
        self.assertNotIn(ENTRY, manifest['source_files'])
        result['profile'] = 'management'
        with self.assertRaisesRegex(AssertionError, 'mismatched results: profile'):
            policy.validate_results(manifest, result)
        manifest['expected_names'][0] = 'substituted check'
        result['profile'] = 'asks'
        result['checks'][0]['name'] = 'substituted check'
        with self.assertRaisesRegex(AssertionError, 'current source registry'):
            policy.validate_results(manifest, result)

    def test_controls_profile_keeps_six_source_checks_separate_from_other_profiles(self):
        manifest, result = self.fixture('controls')
        self.assertEqual(manifest['expected_names'], sorted(policy.CONTROLS_NAMES))
        self.assertEqual(policy.validate_results(manifest, result)['executed'], 6)
        self.assertIn('scripts/ui-production-controls-runtime.cjs', manifest['source_files'])
        self.assertIn('scripts/ui-controls-observation.cjs', manifest['source_files'])
        self.assertNotIn(ENTRY, manifest['source_files'])
        self.assertNotIn('scripts/ui-production-asks-runtime.cjs', manifest['source_files'])
        for profile in ('management', 'asks'):
            with self.subTest(profile=profile), self.assertRaises(AssertionError):
                policy.validate_results(manifest, self.fixture(profile)[1])
        for names in (list(policy.CONTROLS_NAMES)[:-1], [*policy.CONTROLS_NAMES, 'extra'],
                      [*policy.CONTROLS_NAMES[:-1], policy.CONTROLS_NAMES[0]]):
            with self.subTest(names=names), patch.object(policy, 'inventory', return_value=(sorted(names), {})):
                with self.assertRaisesRegex(AssertionError, 'only controls checks'):
                    policy.make_manifest(ROOT, 'controls', HEAD, NONCE)

    def test_canvas_profile_keeps_five_source_checks_separate_from_other_profiles(self):
        manifest, result = self.fixture('canvas')
        self.assertEqual(manifest['expected_names'], sorted(policy.CANVAS_NAMES))
        self.assertEqual(policy.validate_results(manifest, result)['executed'], 5)
        self.assertIn('scripts/ui-production-canvas-runtime.cjs', manifest['source_files'])
        self.assertNotIn(ENTRY, manifest['source_files'])
        self.assertNotIn('scripts/ui-production-controls-runtime.cjs', manifest['source_files'])
        for profile in ('management', 'asks', 'controls'):
            with self.subTest(profile=profile), self.assertRaises(AssertionError):
                policy.validate_results(manifest, self.fixture(profile)[1])
        for names in (list(policy.CANVAS_NAMES)[:-1], [*policy.CANVAS_NAMES, 'extra']):
            with self.subTest(names=names), patch.object(policy, 'inventory', return_value=(sorted(names), {})):
                with self.assertRaisesRegex(AssertionError, 'only canvas checks'):
                    policy.make_manifest(ROOT, 'canvas', HEAD, NONCE)

    def test_real_registry_has_exact_focused_checks_and_dependency_hashes(self):
        manifest, _ = self.fixture()
        names, hashes = policy.inventory(ROOT)
        children, child_hashes = policy.inventory(ROOT, entries=policy.MANAGEMENT_ENTRIES)
        self.assertEqual(len(manifest['expected_names']), 41)
        self.assertEqual(manifest['expected_names'], names)
        self.assertEqual(set(names), set(children) | set(policy.ROOT_NAMES))
        self.assertEqual(manifest['source_files'], hashes)
        self.assertTrue(set(child_hashes) <= set(hashes))
        self.assertEqual(set(manifest), {'schema', 'source_head', 'nonce', 'profile', 'expected_names', 'source_files'})
        for name, digest in hashes.items():
            self.assertEqual(digest, hashlib.sha256((ROOT / name).read_bytes()).hexdigest())
        for profile in ('', 'unknown', 'full'):
            with self.subTest(profile=profile), self.assertRaises(AssertionError):
                policy.make_manifest(ROOT, profile, HEAD, NONCE)
        for head, nonce in (('a'*39, NONCE), ('A'*40, NONCE), (HEAD, 'b'*31), (HEAD, 'not-a-run')):
            with self.subTest(head=head, nonce=nonce), self.assertRaises(AssertionError):
                policy.make_manifest(ROOT, 'management', head, nonce)

    def test_manifest_rejects_unregistered_missing_and_duplicate_source_checks(self):
        children, _ = policy.inventory(ROOT, entries=policy.MANAGEMENT_ENTRIES)
        expected = sorted([*children, *policy.ROOT_NAMES])
        for names in (expected + ['unregistered check'], expected[:-1], expected + expected[:1]):
            with self.subTest(names=names):
                with patch.object(policy, 'inventory', side_effect=[(names, {}), (children, {})]):
                    with self.assertRaisesRegex(AssertionError, 'only management checks'):
                        policy.make_manifest(ROOT, 'management', HEAD, NONCE)

    def test_names_and_hashes_cannot_be_redefined_by_a_matching_ledger(self):
        controls = {
            'missing-hash': lambda value:value['source_files'].pop(ENTRY),
            'wrong-hash': lambda value:value['source_files'].update({ENTRY:'0'*64}),
            'extra-hash': lambda value:value['source_files'].update({'unregistered.cjs':'0'*64}),
            'selected': lambda value:value['expected_names'].__setitem__(0, 'unregistered check'),
            'missing-name': lambda value:value['expected_names'].pop(),
            'duplicate-name': lambda value:value['expected_names'].__setitem__(0, value['expected_names'][1]),
            'extra-field': lambda value:value.update(unregistered=True),
        }
        for fault, mutate in controls.items():
            with self.subTest(fault=fault):
                manifest, result = self.fixture()
                mutate(manifest)
                result['checks'] = [{'name':name, 'passed':True} for name in manifest['expected_names']]
                with self.assertRaisesRegex(AssertionError, 'current source registry'):
                    policy.validate_results(manifest, result)

    def test_native_manifest_types_reject_booleans_floats_and_non_dicts(self):
        manifest, result = self.fixture()
        for value in (True, 1.0):
            changed, ledger = copy.deepcopy(manifest), copy.deepcopy(result)
            changed['schema'] = ledger['schema'] = value
            with self.subTest(schema=value), self.assertRaises(AssertionError):
                policy.validate_results(changed, ledger)
        for changed in (None, [], list(manifest.items())):
            with self.subTest(manifest=changed), self.assertRaises(AssertionError):
                policy.validate_results(changed, result)

    def test_optimized_python_explicitly_rejects_both_public_manifest_paths(self):
        manifest, result = self.fixture()
        program = '''
import importlib.util,json,sys
from pathlib import Path
root=Path(sys.argv[1])
spec=importlib.util.spec_from_file_location('policy',root/'scripts/ui-runtime-profile.py')
policy=importlib.util.module_from_spec(spec);spec.loader.exec_module(policy)
manifest,result=json.loads(sys.argv[2]),json.loads(sys.argv[3])
for name,action in (
    ('make_manifest',lambda:policy.make_manifest(root,manifest['profile'],manifest['source_head'],manifest['nonce'])),
    ('validate_results',lambda:policy.validate_results(manifest,result)),
):
    try: action()
    except AssertionError as error:
        if 'unoptimized Python' not in str(error): raise
        print(name+': optimized execution rejected')
    else: raise RuntimeError(name+' admitted optimized validation')
'''
        outcome = subprocess.run([sys.executable, '-I', '-B', '-O', '-c', program, str(ROOT),
                                  json.dumps(manifest), json.dumps(result)],
                                 text=True, capture_output=True, check=True)
        self.assertEqual(outcome.stdout.splitlines(), [
            'make_manifest: optimized execution rejected', 'validate_results: optimized execution rejected'])

    def test_actual_outcomes_not_wrapper_or_registry_padding(self):
        manifest, result = self.fixture()
        self.assertEqual(policy.validate_results(manifest, result),
                         {'profile':'management', 'executed':41, 'passed':41, 'complete':True})
        mutations = {
            'missing':lambda value:value['checks'].pop(),
            'duplicate':lambda value:value['checks'].append(value['checks'][0]),
            'unexpected':lambda value:value['checks'].append({'name':'unregistered check', 'passed':True}),
            'child-failed':lambda value:value['checks'][0].update(passed=False),
            'retained-error':lambda value:value['checks'][0].update(error='failure with passing row'),
            'nonboolean':lambda value:value['checks'][0].update(passed=1),
            'malformed':lambda value:value['checks'].append(None),
            'missing-checks':lambda value:value.update(checks=None),
            'setup-fault':lambda value:value['failures'].append({'name':'setup'}),
            'cleanup-fault':lambda value:value['failures'].append({'name':'cleanup'}),
            'browser-fault':lambda value:value['errors'].append('pageerror'),
            'incomplete':lambda value:value.update(complete=False),
            'stale-nonce':lambda value:value.update(nonce='c'*32),
            'wrong-head':lambda value:value.update(source_head='c'*40),
            'wrong-profile':lambda value:value.update(profile='unknown'),
            'malformed-schema':lambda value:value.update(schema=True),
        }
        for label, mutate in mutations.items():
            with self.subTest(label=label):
                changed = copy.deepcopy(result)
                mutate(changed)
                with self.assertRaises(AssertionError):
                    policy.validate_results(manifest, changed)
        for value in (None, []):
            with self.assertRaises(AssertionError):
                policy.validate_results(manifest, value)

    def test_every_child_is_required_even_when_both_wrappers_pass(self):
        manifest, result = self.fixture()
        children, _ = policy.inventory(ROOT, entries=policy.MANAGEMENT_ENTRIES)
        wrappers = [policy.ROOT_NAMES[2], policy.ROOT_NAMES[3]]
        for child in children:
            for fault in ('missing', 'failed'):
                with self.subTest(child=child, fault=fault):
                    changed = copy.deepcopy(result)
                    if fault == 'missing':
                        changed['checks'] = [row for row in changed['checks'] if row['name'] != child]
                    else:
                        next(row for row in changed['checks'] if row['name'] == child)['passed'] = False
                    self.assertTrue(all(row['passed'] for row in changed['checks'] if row['name'] in wrappers))
                    with self.assertRaises(AssertionError):
                        policy.validate_results(manifest, changed)


if __name__ == '__main__':
    unittest.main()
