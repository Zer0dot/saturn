#!/usr/bin/env python3
"""Actual launcher diagnostics with injected process, clock and disk; no runtime."""
import importlib.util
import copy
import tempfile
import json
import hashlib
from unittest.mock import patch
from pathlib import Path
from types import SimpleNamespace
import subprocess
import unittest

spec = importlib.util.spec_from_file_location('launcher', Path(__file__).with_name('run-ui-runtime-smoke.py'))
launcher = importlib.util.module_from_spec(spec)
spec.loader.exec_module(launcher)


class LauncherProgressTest(unittest.TestCase):
    def harness(self):
        saved = {}
        tick = iter(range(100, 200))
        progress = launcher.Progress(Path('/synthetic'), clock=lambda: next(tick),
                                     write=lambda path, value: saved.__setitem__(path.name, value))
        return saved, progress

    def test_actual_browser_helper_preserves_command_and_deadline_with_no_real_process(self):
        saved, progress = self.harness()
        calls = []
        def run(command, **options):
            calls.append((command, options))
            return SimpleNamespace(returncode=3)
        code = launcher.run_browser(['node', 'actual-driver'], root='/repo', env={'SYNTHETIC': '1'},
                                    output=Path('/synthetic'), progress=progress, run=run)
        self.assertEqual(code, 3)
        self.assertEqual(calls, [(['node', 'actual-driver'], {'cwd': '/repo', 'env': {'SYNTHETIC': '1'}, 'timeout': 1500})])
        receipt = saved['launcher-progress.json']
        self.assertIsNone(receipt['active_phase'])
        self.assertEqual([row['state'] for row in receipt['events']], ['start', 'end'])
        self.assertEqual(receipt['events'][0]['deadline_seconds'], 1500)
        self.assertGreater(receipt['events'][-1]['duration_seconds'], 0)
        self.assertEqual(receipt['events'][-1]['returncode'], 3)

    def test_actual_timeout_preserves_partial_three_state_names_without_padding_or_payload(self):
        saved, progress = self.harness()
        timeout = subprocess.TimeoutExpired(['node'], 1500)
        def run(*args, **kwargs):
            self.assertEqual(kwargs['timeout'], 1500)
            raise timeout
        def read(path):
            return ({'active': ['case-not-run']} if path.name == 'browser-progress.json' else {
                'checks': [{'name': 'case-pass', 'passed': True},
                           {'name': 'case-fail', 'passed': False, 'error': 'withheld-private-body'}]})
        with self.assertRaises(subprocess.TimeoutExpired) as caught:
            launcher.run_browser(['node'], root='/repo', env={}, output=Path('/synthetic'),
                                 progress=progress, run=run, read=read,
                                 required=['case-pass', 'case-fail', 'case-not-run'])
        self.assertIs(caught.exception, timeout)
        abort = saved['browser-abort.json']
        self.assertEqual(abort['not_executed'], ['case-not-run'])
        self.assertEqual(abort['partial_checks'], [{'name': 'case-pass', 'passed': True},
                                                  {'name': 'case-fail', 'passed': False}])
        self.assertEqual(abort['node_progress']['active'], ['case-not-run'])
        self.assertEqual(abort['deadline_seconds'], 1500)
        self.assertEqual(abort['required_count'], 3)
        self.assertEqual(abort['missing_outcome'], 'NOT EXECUTED')
        self.assertFalse(abort['complete'])
        self.assertNotIn('withheld-private-body', str(saved))

    def test_actual_abort_records_missing_or_corrupt_disk_without_hiding_original_error(self):
        saved, progress = self.harness()
        def run(*args, **kwargs):
            raise KeyboardInterrupt()
        def read(path):
            raise ValueError('private disk detail not copied')
        with self.assertRaises(KeyboardInterrupt):
            launcher.run_browser(['node'], root='/repo', env={}, output=Path('/synthetic'),
                                 progress=progress, run=run, read=read, required=['never-started'])
        self.assertEqual(saved['browser-abort.json']['not_executed'], ['never-started'])
        self.assertEqual(saved['browser-abort.json']['diagnostic_errors'], ['ValueError', 'ValueError'])
        self.assertNotIn('private disk detail', str(saved))

    def test_abort_diagnostics_cannot_mask_primary_with_malformed_rows_or_broken_sink(self):
        for broken in (False, True):
            saved, progress = self.harness()
            original = RuntimeError('primary process fault')
            def run(*args, **kwargs): raise original
            if broken:
                original_write = progress.write
                def write(path, value):
                    if path.name == 'browser-abort.json': raise OSError('secondary diagnostic fault')
                    original_write(path,value)
                progress.write = write
            with self.assertRaises(RuntimeError) as caught:
                launcher.run_browser(['node'],root='/repo',env={},output=Path('/synthetic'),progress=progress,
                    run=run,read=lambda path:{'checks':None},required=['unexecuted'])
            self.assertIs(caught.exception,original)


    def test_actual_inventory_follows_injected_sources_and_requires_literal_cases(self):
        root = Path('/fixture').resolve()
        sources = {
            root / 'scripts/ui-production-runtime-smoke.cjs': "require('./child.cjs'); await check('root', async()=>{});",
            root / 'scripts/child.cjs': "await check('leaf', async()=>{});",
        }
        self.assertEqual(launcher.required_check_names(root, read=sources.__getitem__), ['leaf', 'root'])
        sources[root / 'scripts/child.cjs'] = "await check(dynamic, async()=>{});"
        with self.assertRaisesRegex(AssertionError, 'unresolved required check'):
            launcher.required_check_names(root, read=sources.__getitem__)
        sources[root / 'scripts/child.cjs'] = "await check('root', async()=>{});"
        with self.assertRaisesRegex(AssertionError, 'duplicate required'):
            launcher.required_check_names(root, read=sources.__getitem__)

    def test_zero_exit_requires_current_complete_actual_outcomes_and_fault_free_browser(self):
        child = 'management #410 local name commit is explicit, Enter-efficient and never autosaves'
        wrapper = 'next16 management restores owned fixtures and the host route'
        manifest = launcher.profile_policy.make_manifest(launcher.ROOT, 'management', 'a'*40, 'b'*32)
        self.assertEqual(len(manifest['expected_names']), 41)
        self.assertIn(child, manifest['expected_names'])
        self.assertIn(wrapper, manifest['expected_names'])
        actual = {key:manifest[key] for key in ('schema','source_head','nonce','profile')}
        actual.update(complete=True, checks=[{'name':name, 'passed':True}
                      for name in manifest['expected_names']], failures=[], errors=[])
        failures = {
            'child': 'selected check failed',
            'missing': 'missing or unexpected actual checks',
            'duplicate': 'duplicate actual checks',
            'stale': 'stale or mismatched results: nonce',
            'head': 'stale or mismatched results: source_head',
            'cleanup': 'browser or cleanup faults',
            'pageerror': 'browser or cleanup faults',
            'browser': 'browser fault report missing or failed',
            'browser-identity': 'stale browser report',
            'manifest-shape': 'actual manifest object required',
            'manifest-schema': 'manifest schema',
            'missing-hash': 'manifest does not match current source registry',
            'stale-hash': 'manifest does not match current source registry',
        }
        for mutation, error in ((None, None), *failures.items()):
            with self.subTest(mutation=mutation):
                saved, progress = self.harness()
                value, supplied = copy.deepcopy(actual), copy.deepcopy(manifest)
                if mutation == 'child':
                    next(row for row in value['checks'] if row['name'] == child)['passed'] = False
                elif mutation == 'missing':
                    value['checks'] = [row for row in value['checks'] if row['name'] != child]
                elif mutation == 'duplicate': value['checks'].append(value['checks'][0])
                elif mutation == 'stale': value['nonce'] = 'c'*32
                elif mutation == 'head': value['source_head'] = 'c'*40
                elif mutation == 'cleanup': value['failures'].append({'name':'cleanup'})
                elif mutation == 'pageerror': value['errors'].append('pageerror')
                elif mutation == 'manifest-shape': supplied = list(supplied.items())
                elif mutation == 'manifest-schema': supplied['schema'] = value['schema'] = True
                elif mutation == 'missing-hash':
                    del supplied['source_files']['scripts/ui-production-next16-management-runtime.cjs']
                elif mutation == 'stale-hash':
                    supplied['source_files']['scripts/ui-production-next16-management-runtime.cjs'] = '0'*64
                self.assertTrue(next(row for row in value['checks'] if row['name'] == wrapper)['passed'])
                def read(path):
                    if mutation == 'browser' and path.name == 'browser.json':
                        return {**value,'errors':['pageerror']}
                    if mutation == 'browser-identity' and path.name == 'browser.json':
                        return {**value,'nonce':'c'*32}
                    return value
                def execute():
                    return launcher.run_browser(['node'],root=launcher.ROOT,env={},output=Path('/synthetic'),
                        progress=progress,run=lambda *a,**kw:SimpleNamespace(returncode=0),read=read,
                        required=manifest['expected_names'],manifest=supplied)
                if mutation is None:
                    self.assertEqual(execute(), 0)
                    self.assertEqual(saved['profile-summary.json'],
                                     {'profile':'management','executed':41,'passed':41,'complete':True})
                    self.assertNotIn('browser-abort.json', saved)
                else:
                    with self.assertRaisesRegex(AssertionError, error): execute()
                    self.assertEqual(saved['browser-abort.json']['reason'], 'AssertionError')
                    self.assertNotIn('profile-summary.json', saved)

    def test_launcher_rejects_unknown_profiles_before_starting_a_runtime(self):
        for profile in ('unknown', 'full'):
            with self.subTest(profile=profile), \
                 patch('sys.argv',['launcher','--site','/unused','--output','/unused','--profile',profile]), \
                 patch.object(launcher,'docker') as docker:
                with self.assertRaises(SystemExit) as caught:
                    launcher.main()
                self.assertEqual(caught.exception.code, 2)
                docker.assert_not_called()

    def test_supervisor_binary_is_required_by_and_only_by_the_canvas_profile(self):
        for profile, extra in (('canvas', []), ('controls', ['--supervisor-binary', '/unused'])):
            with self.subTest(profile=profile), \
                 patch('sys.argv',['launcher','--site','/unused','--output','/unused','--profile',profile,*extra]), \
                 patch.object(launcher,'docker') as docker:
                with self.assertRaises(SystemExit) as caught:
                    launcher.main()
                self.assertEqual(caught.exception.code, 2)
                docker.assert_not_called()

    def test_actual_main_keeps_each_profile_through_namespace_and_final_receipt(self):
        for profile, count in [('management', 41), ('asks', 5), ('controls', 6), ('canvas', 5)]:
            with self.subTest(profile=profile):
                self.exercise_main(profile, count)

    def exercise_main(self, profile, count):
        with tempfile.TemporaryDirectory() as directory:
            site, output = Path(directory,'site'), Path(directory,'output')
            site.mkdir(); (site / 'index.html').write_text('synthetic compiled client')
            supervisor = Path(directory,'saturn-supervisor')
            supervisor.write_bytes(b'synthetic supervisor'); supervisor.chmod(0o755)
            extra = ['--supervisor-binary', str(supervisor)] if profile == 'canvas' else []
            copied = {}
            head='a'*40
            def docker(*args):
                if args[0] == 'cp' and str(args[2]).startswith('saturn-ui-regression-'):
                    copied[str(args[2]).split(':', 1)[1]] = Path(args[1]).read_bytes() if Path(args[1]).is_file() else None
                if args[0] == 'exec' and 'sha256sum' in args and '/usr/local/bin/saturn-supervisor' in args:
                    return hashlib.sha256(supervisor.read_bytes()).hexdigest()+'  saturn-supervisor'
                if args[:2] == ('image','inspect'):
                    return json.dumps([{'Id':'synthetic','RepoDigests':[launcher.IMAGE.removeprefix('ghcr.io/')],
                        'Config':{'Labels':{'org.opencontainers.image.version':'0.2.36'}}}])
                if args[0] == 'inspect':
                    return json.dumps({'8080/tcp':[{'HostPort':'12345'}]})
                if args[:3] == ('exec',args[1],'cat'):
                    return json.dumps({'version':1,'pid':42})
                if args[0] == 'exec' and 'sha256sum' in args:
                    return hashlib.sha256((site/'index.html').read_bytes()).hexdigest()+'  index.html'
                if args[0] == 'exec' and '/usr/bin/python3' in args:
                    return '{}'
                return ''
            browser_helper=launcher.run_browser
            def browser(command,**options):
                manifest=options['manifest']
                self.assertEqual(manifest['profile'],profile)
                self.assertEqual(len(manifest['expected_names']),count)
                self.assertEqual(command[-1],str(launcher.ROOT/'scripts'/launcher.profile_policy.PROFILE_ENTRIES[profile]))
                def node(*args,**kwargs):
                    record={key:manifest[key] for key in ('schema','source_head','nonce','profile')}
                    record.update(complete=True,checks=[{'name':name,'passed':True} for name in manifest['expected_names']],failures=[],errors=[])
                    for name in ('check-results.json','browser.json'):
                        (output/name).write_text(json.dumps(record))
                    return SimpleNamespace(returncode=0)
                return browser_helper(command,run=node,**options)
            cleanup_helper=launcher.cleanup_runtime
            def cleanup(*args,**kwargs):
                return cleanup_helper(*args,run=lambda *a,**kw:SimpleNamespace(returncode=0,stdout='',stderr=''),**kwargs)
            class Health:
                status=200
                def __enter__(self): return self
                def __exit__(self,*args): pass
            with patch('sys.argv',['launcher','--site',str(site),'--output',str(output),'--profile',profile,*extra]), \
                 patch.object(launcher.shutil,'disk_usage',return_value=SimpleNamespace(free=9*1024**3)), \
                 patch.object(launcher.subprocess,'check_output',return_value=head), \
                 patch.object(launcher,'docker',side_effect=docker), \
                 patch.object(launcher,'urlopen',return_value=Health()), \
                 patch.object(launcher,'run_browser',side_effect=browser), \
                 patch.object(launcher,'cleanup_runtime',side_effect=cleanup):
                launcher.main()
            manifest=json.loads((output/'run-manifest.json').read_text())
            receipt=json.loads((output/'launcher-result.json').read_text())
            self.assertTrue(receipt['complete'])
            self.assertEqual(receipt['cleanup_faults'],[])
            for key in ('schema','source_head','nonce','profile'):
                self.assertEqual(receipt[key],manifest[key])
            self.assertEqual(json.loads((output/'profile-summary.json').read_text())['executed'],count)
            identity=json.loads((output/'identity.json').read_text())
            # Every profile runs this head's runtime on this head's stack wiring.
            overlay={destination for _, destination, _ in launcher.STACK_OVERLAY}
            self.assertTrue({'/usr/local/bin/agent-ns.py', '/usr/local/bin/entrypoint.sh', '/app/Caddyfile'} <= overlay)
            self.assertEqual(set(identity['stack_overlay']), overlay)
            for source, destination, _ in launcher.STACK_OVERLAY:
                self.assertEqual(copied[destination], (launcher.ROOT/source).read_bytes())
                self.assertEqual(identity['stack_overlay'][destination], hashlib.sha256(copied[destination]).hexdigest())
            if profile == 'canvas':
                self.assertEqual(copied['/usr/local/bin/saturn-supervisor'], b'synthetic supervisor')
                self.assertEqual(identity['supervisor_binary_sha256'], hashlib.sha256(b'synthetic supervisor').hexdigest())
            else:
                self.assertNotIn('/usr/local/bin/saturn-supervisor', copied)
                self.assertNotIn('supervisor_binary_sha256', identity)


    def test_cleanup_attempts_removal_despite_receipt_failure_and_reports_removal_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            saved, progress = self.harness()
            calls=[]
            def run(command,**kwargs):
                calls.append(command)
                return SimpleNamespace(returncode=1 if command[1] in ('exec','rm') else 0,stdout='synthetic-key',stderr='')
            faults=launcher.cleanup_runtime('owned','/synthetic',Path(directory),progress,['synthetic-key'],
                created=True,provider_started=True,run=run)
            self.assertEqual([call[1] for call in calls],['exec','logs','rm'])
            self.assertEqual(len(faults),2)
            self.assertNotIn('synthetic-key',Path(directory,'runtime.log').read_text())
            self.assertIsNone(saved['launcher-progress.json']['active_phase'])

    def test_cleanup_instrument_fault_cannot_skip_owned_resource_removal(self):
        calls=[]
        class BrokenProgress:
            def mark(self,*args,**kwargs): raise OSError('withheld detail')
        with tempfile.TemporaryDirectory() as directory:
            faults=launcher.cleanup_runtime('owned','/synthetic',Path(directory),BrokenProgress(),[],
                created=True,provider_started=False,
                run=lambda command,**kw:(calls.append(command) or SimpleNamespace(returncode=0,stdout='',stderr='')))
        self.assertEqual([call[1] for call in calls],['logs','rm'])
        self.assertTrue(faults)
        self.assertNotIn('withheld detail',str(faults))


if __name__ == '__main__':
    unittest.main()
