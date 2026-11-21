#!/usr/bin/env python3
"""Validate the manual browser workflow's per-run concurrency policy."""
from pathlib import Path
import re
import unittest

WORKFLOW = Path(__file__).resolve().parents[1] / 'workflows/ui-runtime-browser.yml'


def policy():
    block = re.search(r'^concurrency:\n((?:[ \t]+[^\n]*\n)+)', WORKFLOW.read_text(), re.M)
    if block is None:
        raise ValueError('missing workflow concurrency')
    return dict(line.strip().split(': ', 1) for line in block[1].splitlines())


class WorkflowConcurrency(unittest.TestCase):
    def assert_manual_policy(self, spec):
        self.assertEqual(spec['group'], 'ui-runtime-browser-${{ github.run_id }}')
        self.assertEqual(spec['cancel-in-progress'], 'false')

    def test_manual_runs_get_distinct_groups_and_do_not_cancel(self):
        self.assert_manual_policy(policy())

    def test_wrong_groups_or_cancellation_are_detected(self):
        actual = policy()
        mutations = [
            dict(actual, group='ui-${{ github.run_id }}'),
            dict(actual, group='ui-runtime-browser-${{ github.ref }}'),
            dict(actual, group='ci-${{ github.ref }}'),
            dict(actual, **{'cancel-in-progress': 'true'}),
            dict(actual, **{'cancel-in-progress': '${{ github.event_name == \'pull_request\' }}'}),
        ]
        for changed in mutations:
            with self.subTest(policy=changed), self.assertRaises(AssertionError):
                self.assert_manual_policy(changed)


if __name__ == '__main__':
    unittest.main()
