#!/usr/bin/env python3
"""Validate the explicit-only browser diagnostics entry points and source inputs."""
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[1]
BROWSER_WORKFLOWS = (
    'ui-runtime-browser.yml', 'demo-browser.yml', 'selfhost-canvas-authority-vm.yml',
)
# Advisory nightly: scheduled + manual, never on PR/push.
SCHEDULED_BROWSER_WORKFLOWS = {'nightly.yml': {'schedule', 'workflow_dispatch'}}


def events(source):
    block = re.search(r'^on:[ \t]*\n((?:(?:  [^\n]*|)\n)+)', source, re.M)
    if block is None:
        raise AssertionError('expected explicit workflow event mapping')
    return set(re.findall(r'^  ([a-z_]+):', block[1], re.M))


class ManualBrowserTests(unittest.TestCase):
    def test_browser_workflows_require_explicit_manual_dispatch(self):
        for name in BROWSER_WORKFLOWS:
            source = (ROOT / '.github/workflows' / name).read_text()
            with self.subTest(workflow=name):
                self.assertEqual(events(source), {'workflow_dispatch'})
                for event in ('pull_request', 'push', 'schedule', 'workflow_call'):
                    changed = source.replace('  workflow_dispatch:', f'  {event}:\n  workflow_dispatch:', 1)
                    self.assertNotEqual(events(changed), {'workflow_dispatch'})

    def test_manual_focused_sources_and_executed_scripts_exist(self):
        workflow = (ROOT / '.github/workflows/ui-runtime-browser.yml').read_text()
        jobs = workflow.split('\njobs:\n', 1)[1]
        executed = set(re.findall(r'(?<![\w./-])scripts/[\w./-]+', jobs))
        for path in sorted(executed):
            with self.subTest(path=path):
                self.assertTrue((ROOT / path).is_file(), path)

    def test_automatic_ci_keeps_native_checks_without_browser_launches(self):
        ci = (ROOT / '.github/workflows/ci.yml').read_text()
        jobs = set(re.findall(r'^  ([a-z][a-z0-9-]*):', ci.split('\njobs:\n', 1)[1], re.M))
        self.assertTrue({'workspace', 'runtime', 'runtime-macos-workspace', 'harness', 'isolation-startup'} <= jobs)
        self.assertNotIn('demo-browser', jobs)
        self.assertNotRegex(ci.lower(), r'chromium|playwright|demo_browser|run-ui-runtime-smoke')

    def test_every_browser_workflow_in_the_project_is_explicit_only(self):
        launches = re.compile(r'playwright|chromium|demo_browser|run-ui-runtime-smoke\.py', re.I)
        found = set()
        for workflow in (ROOT / '.github/workflows').glob('*.y*ml'):
            source = workflow.read_text()
            if launches.search(source):
                found.add(workflow.name)
                allowed = SCHEDULED_BROWSER_WORKFLOWS.get(workflow.name, {'workflow_dispatch'})
                self.assertEqual(events(source), allowed, workflow.name)
        self.assertEqual(found, set(BROWSER_WORKFLOWS) | set(SCHEDULED_BROWSER_WORKFLOWS))


if __name__ == '__main__':
    unittest.main()
