#!/usr/bin/env python3
"""Keep the published selfhost image open-auth and both-UI capable.

Exercise the actual Dockerfile's shell expansion with the actual workflow
build args; this is not a Docker build or proof of published image bytes.
"""
import os
from pathlib import Path
import re
import shlex
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = (ROOT / '.github/workflows/tenant-image.yml').read_text()
DOCKERFILE = (ROOT / 'Dockerfile').read_text()


def build_arg(name):
    matches = re.findall(r'^\s+' + re.escape(name) + r'=(.*)$', WORKFLOW, re.MULTILINE)
    if len(matches) != 1:
        raise AssertionError(f'Expected one shared image build argument for {name}')
    return matches[0]


class TenantUiFeatures(unittest.TestCase):
    def test_published_selfhost_keeps_open_auth_and_includes_both_interfaces(self):
        self.assertEqual(shlex.split(build_arg('SATURN_CARGO_FLAGS')), ['--no-default-features'])
        self.assertEqual(shlex.split(build_arg('DX_FLAGS')),
                         ['--no-default-features', '--features', 'web,ui-production'])
        # No hosted auth, gallery, or default-selection change is needed to ship
        # the production root. Both architecture legs use this shared step.
        self.assertIn('platforms: linux/${{ matrix.arch }}', WORKFLOW)

    def test_actual_docker_shell_receives_both_features_in_one_argument(self):
        commands = re.findall(r'^\s*&& (dx build[^\n]*?)\s*\\\s*$', DOCKERFILE,
                              re.MULTILINE)
        self.assertEqual(len(commands), 1, 'Inspect a changed Docker build command explicitly')
        self.assertIn('${DX_FLAGS}', commands[0])
        with tempfile.TemporaryDirectory() as temp:
            dx = Path(temp) / 'dx'
            dx.write_text('#!/bin/sh\nprintf "%s\\n" "$@"\n')
            dx.chmod(0o755)
            result = subprocess.run(['sh', '-c', commands[0]], env={
                'PATH': temp + ':' + os.environ['PATH'], 'DX_FLAGS': build_arg('DX_FLAGS')},
                check=True, capture_output=True, text=True)
        self.assertEqual(result.stdout.splitlines(), [
            'build', '--release', '--platform', 'web', '--no-default-features',
            '--features', 'web,ui-production'])

    def test_feature_regression_is_run_by_required_workspace_ci(self):
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        workspace = workflow[:workflow.index('\n  runtime:\n')]
        self.assertIn('python3 .github/scripts/test-tenant-ui-features.py', workspace)


if __name__ == '__main__':
    unittest.main()
