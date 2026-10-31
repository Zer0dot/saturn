#!/usr/bin/env python3
"""Cheap selection, source registry and actual-ledger negative controls."""
import copy
import ast
import fnmatch
import re
import importlib.util
import json
import hashlib
from pathlib import Path
import tempfile
import subprocess
import sys
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('profile_policy', Path(__file__).with_name('ui-runtime-profile.py'))
policy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(policy)
ROOT = Path(__file__).resolve().parents[1]
HEAD, NONCE = 'a' * 40, 'b' * 32


class SelectionTest(unittest.TestCase):
    def test_only_the_ten_literal_covered_files_admit_focused(self):
        self.assertEqual(len(policy.MANAGEMENT_PATHS), 10)
        for path in policy.MANAGEMENT_PATHS:
            with self.subTest(path=path):
                choice = policy.select_profile([path])
                self.assertEqual(choice['profile'], 'management')
                self.assertFalse(choice['verify_management'])
        self.assertEqual(policy.select_profile(list(policy.MANAGEMENT_PATHS))['profile'], 'management')

    def test_unknown_mixed_shared_new_and_absent_paths_fall_back_to_full(self):
        covered = sorted(policy.MANAGEMENT_PATHS)[0]
        for paths in (None, [], ['unknown'], [covered, 'unknown'],
                      ['crates/saturn-app-client/assets/ui-shell.css'],
                      ['crates/saturn-app-client/src/production/management/new.rs'],
                      ['crates/saturn-app-client/src/ui/dialog.rs'], ['Cargo.lock']):
            with self.subTest(paths=paths):
                self.assertEqual(policy.select_profile(paths)['profile'], 'full')

    def test_infrastructure_never_self_exempts_and_requests_distinct_proof(self):
        for path in policy.INFRASTRUCTURE_PATHS:
            choice = policy.select_profile([path])
            self.assertEqual(choice['profile'], 'full')
            self.assertTrue(choice['verify_management'])
        self.assertFalse(policy.select_profile(['Cargo.lock'])['verify_management'])

    def test_nul_diff_keeps_both_rename_and_copy_sides(self):
        covered = sorted(policy.MANAGEMENT_PATHS)[0]
        for status in ('R100', 'C075'):
            raw = (status + '\0unknown\nname\0' + covered + '\0').encode()
            paths = policy.parse_changes(raw)
            self.assertEqual(paths, ['unknown\nname', covered])
            self.assertEqual(policy.select_profile(paths)['profile'], 'full')
        self.assertEqual(policy.parse_changes(('M\0' + covered + '\0').encode()), [covered])

    def test_corrupt_or_unresolved_diff_is_not_a_narrow_diff(self):
        for raw in (b'M\0unterminated', b'R100\0one\0', b'U\0conflict\0', b'M\0../escape\0', b'M\0\xff\0'):
            with self.subTest(raw=raw), self.assertRaises((AssertionError, UnicodeError)):
                policy.parse_changes(raw)

    def test_manual_default_and_full_are_full_and_explicit_management_is_standalone(self):
        for requested in ('auto', 'full'):
            self.assertEqual(policy.select_profile(None, event='workflow_dispatch', requested=requested)['profile'], 'full')
        focused = policy.select_profile(None, event='workflow_dispatch', requested='management')
        self.assertEqual(focused, {'profile':'management', 'reason':'explicit manual selection', 'verify_management':False})
        self.assertTrue(policy.select_profile(None, event='workflow_dispatch', requested='full', verify=True)['verify_management'])
        for kwargs in ({'requested':'unknown'}, {'requested':'management'},
                       {'event':'workflow_dispatch', 'requested':'management', 'verify':True}):
            with self.assertRaises(AssertionError):
                policy.select_profile(None, **kwargs)

    def test_real_git_observation_handles_copy_rename_delete_nul_and_missing_base(self):
        covered='scripts/ui-production-next16-management-runtime.cjs'
        for operation in ('copy','rename','delete','nul','missing-base'):
            with self.subTest(operation=operation), tempfile.TemporaryDirectory() as directory:
                root=Path(directory)
                def git(*args):
                    return subprocess.check_output(['git',*args],cwd=root,text=True).strip()
                git('init','-q');git('config','user.name','Fixture');git('config','user.email','fixture@example.invalid')
                git('config','diff.renames','false')
                source=root/'unknown-source.cjs'
                source.write_text(''.join(f'original source line {number} with unique content\n' for number in range(100)))
                destination=root/covered
                destination.parent.mkdir(parents=True)
                if operation=='delete':destination.write_text('covered original')
                git('add','.');git('commit','-qm','base');base=git('rev-parse','HEAD')
                if operation=='copy':destination.write_bytes(source.read_bytes())
                elif operation=='rename':source.rename(destination)
                elif operation=='delete':destination.unlink()
                else:(root/'unknown\nname.cjs').write_text('changed')
                git('add','-A');git('commit','-qm','change')
                event,output=root/'event.json',root/'selection.json'
                event.write_text(json.dumps({'pull_request':{'base':{'sha':'0'*40 if operation=='missing-base' else base}}}))
                subprocess.run([sys.executable,str(ROOT/'scripts/ui-runtime-profile.py'),
                    '--root',str(root),'--event','pull_request','--event-path',str(event),'--output',str(output)],
                    text=True,capture_output=True,check=True)
                choice=json.loads(output.read_text())
                self.assertEqual(choice['profile'],'management' if operation=='delete' else 'full')
                if operation in ('copy','rename'):
                    self.assertEqual(set(choice['changed_paths']),{'unknown-source.cjs',covered})
                if operation=='nul':self.assertEqual(choice['changed_paths'],['unknown\nname.cjs'])
                if operation=='missing-base':
                    self.assertIsNone(choice['changed_paths'])
                    self.assertEqual(choice['diff_fault'],'CalledProcessError')


    def test_actual_workflow_path_filters_cover_policy_source_graph_and_build_inputs(self):
        source = (ROOT / '.github/workflows/ui-runtime-browser.yml').read_text()
        paths = re.search(r'  pull_request:\n    paths:\n((?:      - [^\n]+\n)+)', source)
        self.assertIsNotNone(paths, 'workflow filter format must be reviewed')
        filters = [ast.literal_eval(line.split('- ',1)[1]) for line in paths[1].splitlines()]
        _, graph = policy.inventory(ROOT)
        required = set(graph) | policy.INFRASTRUCTURE_PATHS | policy.MANAGEMENT_PATHS | {
            'scripts/ui-observe-response.cjs', 'scripts/ui-held-response.cjs', 'scripts/ui-cleanup-agents.cjs',
            'scripts/test-ui-production-next16-management-poll.cjs',
            'scripts/ui-runtime-provider.py', 'scripts/seed-ui-configuration-fixtures.py',
            '.github/scripts/prepare-isolation-runner.sh',
            'Cargo.toml','Cargo.lock','saturn/Cargo.toml','saturn/Cargo.lock',
            'rust-toolchain','rust-toolchain.toml','saturn/rust-toolchain.toml',
            '.cargo/config.toml','saturn/.cargo/config.toml','saturn/build.rs',
            'saturn/migrations/future.sql','crates/saturn-app-auth/src/lib.rs',
        }
        for path in required:
            with self.subTest(path=path):
                self.assertTrue(any(fnmatch.fnmatchcase(path, pattern) for pattern in filters), path)


    def test_actual_cli_missing_diff_selects_full_and_reports_observation_fault(self):
        with tempfile.TemporaryDirectory() as directory:
            event, output = Path(directory, 'event.json'), Path(directory, 'policy.json')
            event.write_text('{}')
            with patch('sys.argv', ['policy', '--event','pull_request','--event-path',str(event),'--output',str(output)]):
                policy.main()
            result = json.loads(output.read_text())
            self.assertEqual(result['profile'], 'full')
            self.assertEqual(result['diff_fault'], 'KeyError')
            self.assertIsNone(result['changed_paths'])


class ManifestTest(unittest.TestCase):
    def test_real_source_registry_retains_full_and_whole_management_boundaries(self):
        full = policy.make_manifest(ROOT, 'full', HEAD, NONCE)
        focused = policy.make_manifest(ROOT, 'management', HEAD, NONCE)
        self.assertEqual(len(full['expected_names']), 167)
        self.assertEqual(full['not_selected'], [])
        self.assertEqual(len(focused['expected_names']), 41)
        self.assertEqual(len(focused['not_selected']), 126)
        children, _ = policy.inventory(ROOT, entries=policy.MANAGEMENT_ENTRIES)
        self.assertEqual(set(focused['expected_names']), set(children) | set(policy.ROOT_NAMES))
        self.assertEqual(set(focused['expected_names']) | set(focused['not_selected']), set(full['expected_names']))
        self.assertEqual(full['source_files'], focused['source_files'])
        for profile in ('', 'unknown'):
            with self.assertRaises(AssertionError):
                policy.make_manifest(ROOT, profile, HEAD, NONCE)

    def test_actual_legacy_children_and_hash_join_full_only_through_the_real_require(self):
        full = policy.make_manifest(ROOT, 'full', HEAD, NONCE)
        focused = policy.make_manifest(ROOT, 'management', HEAD, NONCE)
        children, hashes = policy.inventory(ROOT, entries=('ui-legacy-settings-runtime.cjs',))
        wrapper = 'legacy settings suite completes with restored owned state'
        self.assertEqual(len(children), 5)
        additions = set(children) | {wrapper}
        self.assertEqual(len(additions), 6)
        self.assertTrue(additions <= set(full['expected_names']))
        self.assertTrue(additions.isdisjoint(focused['expected_names']))
        self.assertTrue(additions <= set(focused['not_selected']))
        module = 'scripts/ui-legacy-settings-runtime.cjs'
        self.assertEqual(hashes[module], hashlib.sha256((ROOT / module).read_bytes()).hexdigest())
        for path, digest in hashes.items():
            self.assertEqual(full['source_files'][path], digest)
            self.assertEqual(focused['source_files'][path], digest)

    def test_full_requires_each_actual_legacy_child_even_with_a_passing_wrapper(self):
        manifest = policy.make_manifest(ROOT, 'full', HEAD, NONCE)
        children, _ = policy.inventory(ROOT, entries=('ui-legacy-settings-runtime.cjs',))
        result = {key:manifest[key] for key in ('schema','source_head','nonce','profile')}
        result.update(complete=True, failures=[], errors=[], checks=[
            {'name':name, 'passed':True} for name in manifest['expected_names']])
        summary = policy.validate_results(manifest, result)
        self.assertEqual((summary['executed'], summary['passed'], summary['not_selected']), (167,167,[]))
        for child in children:
            for fault in ('missing', 'failed'):
                with self.subTest(child=child, fault=fault):
                    changed = copy.deepcopy(result)
                    if fault == 'missing':
                        changed['checks'] = [row for row in changed['checks'] if row['name'] != child]
                    else:
                        next(row for row in changed['checks'] if row['name'] == child)['passed'] = False
                    wrapper = next(row for row in changed['checks'] if row['name'] ==
                                   'legacy settings suite completes with restored owned state')
                    self.assertTrue(wrapper['passed'])
                    with self.assertRaises(AssertionError):
                        policy.validate_results(manifest, changed)

    def fixture(self):
        manifest = policy.make_manifest(ROOT, 'management', HEAD, NONCE)
        result = {key:manifest[key] for key in ('schema','source_head','nonce','profile')}
        result.update(complete=True, failures=[], errors=[], checks=[
            {'name':name, 'passed':True} for name in manifest['expected_names']])
        return manifest, result

    def test_manifest_arithmetic_selection_and_hashes_cannot_be_redefined_by_the_ledger(self):
        for profile in ('full', 'management'):
            for fault in ('stale-count', 'missing-legacy-hash', 'wrong-legacy-hash', 'extra-legacy-hash', 'selected',
                          'not-selected', 'swapped-selection'):
                if profile == 'full' and fault in ('not-selected', 'swapped-selection'):
                    continue
                with self.subTest(profile=profile, fault=fault):
                    manifest = policy.make_manifest(ROOT, profile, HEAD, NONCE)
                    if fault == 'stale-count':
                        manifest['full_count'] = 158
                    elif fault == 'missing-legacy-hash':
                        del manifest['source_files']['scripts/ui-legacy-settings-runtime.cjs']
                    elif fault == 'wrong-legacy-hash':
                        manifest['source_files']['scripts/ui-legacy-settings-runtime.cjs'] = '0' * 64
                    elif fault == 'extra-legacy-hash':
                        path = 'scripts/ui-legacy-settings-runtime.test.cjs'
                        manifest['source_files'][path] = hashlib.sha256((ROOT / path).read_bytes()).hexdigest()
                    elif fault == 'selected':
                        manifest['expected_names'][0] = 'unregistered selected check'
                    elif fault == 'not-selected':
                        manifest['not_selected'][0] = 'unregistered not-selected check'
                    else:
                        manifest['expected_names'][0], manifest['not_selected'][0] = (
                            manifest['not_selected'][0], manifest['expected_names'][0])
                    result = {key:manifest[key] for key in ('schema','source_head','nonce','profile')}
                    result.update(complete=True, failures=[], errors=[], checks=[
                        {'name':name, 'passed':True} for name in manifest['expected_names']])
                    with self.assertRaises(AssertionError):
                        policy.validate_results(manifest, result)

    def test_stale_158_full_inventory_with_its_matching_ledger_is_rejected(self):
        manifest = policy.make_manifest(ROOT, 'full', HEAD, NONCE)
        children, _ = policy.inventory(ROOT, entries=('ui-legacy-settings-runtime.cjs',))
        composer, _ = policy.inventory(ROOT, entries=('ui-legacy-composer-runtime.cjs',))
        excluded = set(children) | set(composer) | {
            'legacy settings suite completes with restored owned state',
            'legacy composer suite completes with owned cleanup'}
        manifest['expected_names'] = [name for name in manifest['expected_names'] if name not in excluded]
        manifest['full_count'] = 158
        self.assertEqual(len(manifest['expected_names']), 158)
        result = {key:manifest[key] for key in ('schema','source_head','nonce','profile')}
        result.update(complete=True, failures=[], errors=[], checks=[
            {'name':name, 'passed':True} for name in manifest['expected_names']])
        with self.assertRaises(AssertionError):
            policy.validate_results(manifest, result)

    def test_native_manifest_types_reject_booleans_floats_and_non_dicts(self):
        manifest, result = self.fixture()
        for field, value in (('schema', True), ('schema', 1.0), ('full_count', True), ('full_count', 167.0)):
            with self.subTest(field=field, value=value):
                changed = copy.deepcopy(manifest)
                changed[field] = value
                ledger = copy.deepcopy(result)
                if field == 'schema':
                    ledger[field] = value
                with self.assertRaises(AssertionError):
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

    def test_actual_outcomes_not_wrapper_or_full_registry_padding(self):
        manifest, result = self.fixture()
        summary = policy.validate_results(manifest, result)
        self.assertEqual((summary['executed'], summary['passed'], len(summary['not_selected'])), (41,41,126))
        mutations = {
            'missing':lambda value:value['checks'].pop(),
            'duplicate':lambda value:value['checks'].append(value['checks'][0]),
            'unselected':lambda value:value['checks'].append({'name':manifest['not_selected'][0], 'passed':True}),
            'child-failed-wrapper-passed':lambda value:value['checks'][0].update(passed=False),
            'nonboolean':lambda value:value['checks'][0].update(passed=1),
            'malformed':lambda value:value['checks'].append(None),
            'setup-fault':lambda value:value['failures'].append({'name':'setup'}),
            'cleanup-fault':lambda value:value['failures'].append({'name':'cleanup'}),
            'browser-fault':lambda value:value['errors'].append('pageerror'),
            'incomplete':lambda value:value.update(complete=False),
            'stale-nonce':lambda value:value.update(nonce='c'*32),
            'wrong-head':lambda value:value.update(source_head='c'*40),
            'wrong-profile':lambda value:value.update(profile='full'),
            'malformed-schema':lambda value:value.update(schema=True),
        }
        for label, mutate in mutations.items():
            with self.subTest(label=label):
                changed = copy.deepcopy(result)
                mutate(changed)
                with self.assertRaises(AssertionError):
                    policy.validate_results(manifest, changed)


class CompletedFullTest(unittest.TestCase):
    def fixture(self, root, red=False):
        output, site, binary = root/'evidence', root/'site', root/'runtime'
        output.mkdir(); site.mkdir(); binary.write_bytes(b'compiled runtime')
        (site/'index.html').write_bytes(b'compiled client')
        digest = lambda value: hashlib.sha256(value).hexdigest()
        manifest = policy.make_manifest(ROOT, 'full', HEAD, NONCE)
        run_identity = {key:manifest[key] for key in ('schema','source_head','nonce','profile')}
        rows = [{'name':name, 'passed':True} for name in manifest['expected_names']]
        if red:
            rows[0].update(passed=False, error='actual check failed')
            next(row for row in rows if row['name']==policy.ROOT_NAMES[-1]).update(passed=False, error='uncaught browser error')
        failures = [{'name':row['name'],'error':row['error']} for row in rows if not row['passed']]
        actual = {**run_identity,'complete':True,'checks':rows,'failures':failures,'errors':['genuine error'] if red else [],'global_error_boundary_count':int(red)}
        build = {'source_head':HEAD,'runtime_binary_sha256':digest(binary.read_bytes()),'run_id':'123','run_attempt':'1'}
        archive = {'name':'compiled-site.tar.gz','bytes':7,'sha256':digest(b'archive'),'root':'public/'}
        exported = {'source_head':HEAD,'source_tracked_clean':True,'archive':archive,
                    'files':{'index.html':{'sha256':digest((site/'index.html').read_bytes())}}}
        static = {'source_head':HEAD,'archive':archive,'manifest':{'name':'compiled-site-manifest.json',
                  'sha256':digest((json.dumps(exported)+'\n').encode())}}
        identity = {'profile':'full','nonce':NONCE,'client_head':HEAD,'runtime_head':HEAD,
                    'runtime_binary_sha256':build['runtime_binary_sha256'],'runtime_build_receipt':build,
                    'client_files':{'index.html':exported['files']['index.html']['sha256']},'review_static_artifact':static}
        def progress(phases):
            return {'active':[],'events':[{'phase':phase,'state':state,'returncode':int(red)}
                    for phase in phases for state in ('start','end')]}
        receipts = {'run-manifest.json':manifest,'check-results.json':actual,'browser.json':copy.deepcopy(actual),
                    'runtime-build-receipt.json':build,'identity.json':identity,'compiled-site-manifest.json':exported,
                    'compiled-site-receipt.json':static,
                    'launcher-result.json':{**run_identity,'returncode':int(red),'primary_fault':None,'cleanup_faults':[],'complete':not red},
                    'launcher-progress.json':{**progress(('setup','browser','cleanup','cleanup-provider-receipt','cleanup-runtime-log','cleanup-container')),'active_phase':None},
                    'browser-progress.json':progress(('browser-setup','browser-final-cleanup','final-browser-evidence','final-dogfood-trace','final-context-close','final-browser-close'))}
        (output/'compiled-site.tar.gz').write_bytes(b'archive')
        def invoke(primary_outcome=None):
            for name,value in receipts.items(): (output/name).write_text(json.dumps(value)+'\n')
            return policy.inspect_completed_full(ROOT,output,site,binary,head=HEAD,run_id='123',run_attempt='1',
                                                  primary_outcome=primary_outcome or ('failure' if red else 'success'))
        return receipts, invoke, output, site, binary

    def test_completed_green_and_red_attest_execution_not_acceptance(self):
        for red in (False,True):
            with self.subTest(red=red), tempfile.TemporaryDirectory() as directory:
                receipts,invoke,_,_,_=self.fixture(Path(directory),red)
                result=invoke()
                self.assertTrue(result['execution_complete'])
                self.assertEqual((result['executed'],result['passed'],result['failed']),(167,165 if red else 167,2 if red else 0))
                self.assertEqual(result['verdict'],'FAILED' if red else 'PASSED')
                if red:
                    with self.assertRaises(AssertionError):policy.validate_results(receipts['run-manifest.json'],receipts['check-results.json'])

    def test_completed_manifest_rejects_coherent_boolean_schema_and_float_count(self):
        for field, value in (('schema', True), ('full_count', 167.0)):
            with self.subTest(field=field), tempfile.TemporaryDirectory() as directory:
                receipts, invoke, _, _, _ = self.fixture(Path(directory))
                receipts['run-manifest.json'][field] = value
                if field == 'schema':
                    for name in ('check-results.json', 'browser.json', 'launcher-result.json'):
                        receipts[name][field] = value
                with self.assertRaises(AssertionError):
                    invoke()

    def test_partial_stale_faulted_or_contradictory_full_never_qualifies(self):
        def stale_build(receipts):
            receipts['runtime-build-receipt.json']['run_id']='122'
            receipts['identity.json']['runtime_build_receipt']['run_id']='122'
        controls = {
            'missing':lambda r:r['check-results.json']['checks'].pop(),
            'duplicate':lambda r:r['check-results.json']['checks'].append(r['check-results.json']['checks'][0]),
            'unexpected':lambda r:r['check-results.json']['checks'][0].update(name='not selected'),
            'nonboolean':lambda r:r['check-results.json']['checks'][0].update(passed=1),
            'head':lambda r:r['check-results.json'].update(source_head='c'*40),
            'nonce':lambda r:r['launcher-result.json'].update(nonce='c'*32),
            'source':lambda r:r['run-manifest.json']['source_files'].update({'scripts/ui-runtime-profile.cjs':'0'*64}),
            'incomplete':lambda r:r['check-results.json'].update(complete=False),
            'setup':lambda r:r['launcher-result.json'].update(primary_fault='RuntimeError'),
            'timeout':lambda r:r['launcher-progress.json']['events'][3].update(state='abort'),
            'active':lambda r:r['browser-progress.json'].update(active=['final-context-close']),
            'cleanup':lambda r:r['launcher-result.json'].update(cleanup_faults=['removal']),
            'missing-phase':lambda r:r['browser-progress.json']['events'].pop(),
            'missing-browser-setup':lambda r:r['browser-progress.json'].update(events=[e for e in r['browser-progress.json']['events'] if e['phase']!='browser-setup']),
            'exit':lambda r:r['launcher-result.json'].update(returncode=0),
            'errors-exit':lambda r:r['launcher-result.json'].update(returncode=3),
            'failures':lambda r:r['check-results.json'].update(failures=[]),
            'post-check-fault':lambda r:r['check-results.json']['failures'].append({'name':'final-context-close','error':'failed'}),
            'passed-error':lambda r:r['check-results.json']['checks'][1].update(error='retained error'),
            'stale-same-head-build':stale_build,
            'stale-attempt':lambda r:r['runtime-build-receipt.json'].update(run_attempt='2'),
            'embedded-build':lambda r:r['identity.json'].update(runtime_build_receipt={}),
            'static':lambda r:r['compiled-site-receipt.json'].update(source_head='c'*40),
            'delivered':lambda r:r['identity.json']['client_files'].update({'index.html':'0'*64}),
        }
        for name,mutate in controls.items():
            with self.subTest(name=name), tempfile.TemporaryDirectory() as directory:
                receipts,invoke,_,_,_=self.fixture(Path(directory),True);mutate(receipts)
                with self.assertRaises((AssertionError,KeyError,TypeError)):invoke()

    def test_missing_abort_changed_binary_archive_and_site_reject(self):
        for fault in ('missing','abort','binary','archive','site'):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as directory:
                receipts,invoke,output,site,binary=self.fixture(Path(directory))
                if fault=='missing':del receipts['browser.json']
                elif fault=='abort':(output/'browser-abort.json').write_text('{}')
                elif fault=='binary':binary.write_bytes(b'other runtime')
                elif fault=='archive':(output/'compiled-site.tar.gz').write_bytes(b'other archive')
                else:(site/'index.html').write_bytes(b'other client')
                with self.assertRaises((AssertionError,FileNotFoundError)):invoke()

    def test_coherent_red_exit_cannot_admit_post_check_or_contradictory_browser_errors(self):
        for fault in ('all-pass-late-error', 'post-snapshot-extension', 'global-failed-without-errors'):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as directory:
                red = fault != 'all-pass-late-error'
                r,invoke,_,_,_=self.fixture(Path(directory),red)
                if fault == 'all-pass-late-error':
                    for name in ('check-results.json','browser.json'):r[name]['errors']=['genuine late error']
                    r['launcher-result.json'].update(returncode=1,complete=False)
                    for event in r['launcher-progress.json']['events']:
                        if event['phase']=='browser' and event['state']=='end':event['returncode']=1
                elif fault == 'post-snapshot-extension':
                    r['check-results.json']['errors'].append('genuine cleanup pageerror')
                else:
                    for name in ('check-results.json','browser.json'):r[name]['errors']=[]
                with self.assertRaises(AssertionError):invoke(primary_outcome='failure')

    def test_actual_global_boundary_rejects_coherent_late_errors_and_malformed_counts(self):
        for fault in ('late', 'missing', 'bool', 'negative', 'fractional'):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as directory:
                r,invoke,_,_,_=self.fixture(Path(directory),True)
                for name in ('check-results.json','browser.json'):
                    if fault == 'late':r[name]['errors']=['A','B']
                    elif fault == 'missing':del r[name]['global_error_boundary_count']
                    else:r[name]['global_error_boundary_count']={'bool':True,'negative':-1,'fractional':1.0}[fault]
                with self.assertRaises((AssertionError,KeyError)):invoke(primary_outcome='failure')
        with tempfile.TemporaryDirectory() as directory:
            r,invoke,_,_,_=self.fixture(Path(directory),True)
            for name in ('check-results.json','browser.json'):
                r[name].update(errors=['A','B'],global_error_boundary_count=2)
            self.assertEqual(invoke()['verdict'],'FAILED')

    def test_unexplained_nonzero_and_green_exit_with_errors_reject(self):
        for fault in ('unexplained','errors'):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as directory:
                r,invoke,_,_,_=self.fixture(Path(directory))
                if fault=='unexplained':r['launcher-result.json'].update(returncode=1,complete=False)
                else:r['check-results.json']['errors'].append('late error')
                with self.assertRaises(AssertionError):invoke()


if __name__ == '__main__':
    unittest.main()
