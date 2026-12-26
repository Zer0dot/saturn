#!/usr/bin/env python3
"""Keep the published selfhost image capable of both interfaces.

Exercise the actual Dockerfile's shell expansion; this is not a Docker build
or proof of published image bytes.
"""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = (ROOT / '.github/workflows/tenant-image.yml').read_text()
DOCKERFILE = (ROOT / 'Dockerfile').read_text()


class TenantUiFeatures(unittest.TestCase):
    def test_both_architectures_build_the_same_dockerfile(self):
        self.assertIn('platforms: linux/${{ matrix.arch }}', WORKFLOW)
        self.assertIn('target: tenant', WORKFLOW)

    def test_actual_docker_shell_receives_both_features_in_one_argument(self):
        commands = re.findall(r'^\s*&& (dx build[^\n]*?)\s*\\\s*$', DOCKERFILE,
                              re.MULTILINE)
        self.assertEqual(len(commands), 1, 'Inspect a changed Docker build command explicitly')
        with tempfile.TemporaryDirectory() as temp:
            dx = Path(temp) / 'dx'
            dx.write_text('#!/bin/sh\nprintf "%s\\n" "$@"\n')
            dx.chmod(0o755)
            result = subprocess.run(['sh', '-c', commands[0]], env={'PATH': temp + ':' + os.environ['PATH']},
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
