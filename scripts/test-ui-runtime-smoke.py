#!/usr/bin/env python3
"""Actual launcher diagnostics with injected process, clock and disk; no runtime."""
import importlib.util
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

    def test_actual_inventory_follows_injected_sources_and_expands_only_finite_cases(self):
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

    def test_actual_inventory_expands_finite_response_and_grouped_names_from_injected_source(self):
        root = Path('/fixture').resolve()
        source = """for (const [suite, run] of [
          ['response one', require('./leaf.cjs').one], ['response two', require('./leaf.cjs').two],
        ]) await check(suite + ' (response-fixture-only)', async()=>{});
        for(const[grouped,marker]of [[false,'single'],[true,'grouped']]){
          await check('daily '+(grouped?'group':'single')+' tail',async()=>{});
        }"""
        sources = {root / 'scripts/ui-production-runtime-smoke.cjs': source, root / 'scripts/leaf.cjs': ''}
        self.assertEqual(launcher.required_check_names(root, read=sources.__getitem__), [
            'daily group tail', 'daily single tail', 'response one (response-fixture-only)',
            'response two (response-fixture-only)'])


if __name__ == '__main__':
    unittest.main()
