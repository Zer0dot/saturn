#!/usr/bin/env python3
"""Portable tests for the disposable-runner preparation; no real sysctl writes."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name('prepare-isolation-runner.sh')


class PrepareRunner(unittest.TestCase):
    def test_refuses_a_non_actions_host_before_any_preparation(self):
        result = subprocess.run(['bash', str(SCRIPT)], env={'PATH': os.environ['PATH']},
                                capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('requires disposable GitHub Actions', result.stderr)

    def test_records_and_changes_only_the_documented_disposable_prerequisite(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            state = root / 'state'
            state.write_text('1\n')
            programs = {
                'uname': '#!/bin/sh\necho 6.8.0-test\n',
                'sudo': '#!/bin/sh\nexec "$@"\n',
                'sysctl': '''#!/bin/sh
case "$*" in
  '-n kernel.apparmor_restrict_unprivileged_userns') /bin/cat "$TEST_STATE" ;;
  '-w kernel.apparmor_restrict_unprivileged_userns=0') echo 0 > "$TEST_STATE" ;;
  *) exit 99 ;;
esac
''',
            }
            for name, text in programs.items():
                path = root / name
                path.write_text(text)
                path.chmod(0o755)
            result = subprocess.run(['bash', str(SCRIPT)], env={
                'PATH': str(root) + ':' + os.environ['PATH'], 'GITHUB_ACTIONS': 'true',
                'RUNNER_TEMP': temp, 'TEST_STATE': str(state)}, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(state.read_text(), '0\n')
            self.assertIn('ISOLATION_RUNNER_USERNS_RESTRICTION_BEFORE=1', result.stdout)
            self.assertIn('ISOLATION_RUNNER_USERNS_RESTRICTION_AFTER=0', result.stdout)

    def test_prepares_before_both_docker_probes_not_only_the_later_shell_test(self):
        workflow = SCRIPT.parents[1] / 'workflows' / 'ci.yml'
        source = workflow.read_text()
        runtime = source[source.index('  runtime:\n'):source.index('  runtime-macos-workspace:\n')]
        startup = source[source.index('  isolation-startup:\n'):]
        self.assertLess(runtime.index('bash .github/scripts/prepare-isolation-runner.sh'),
                        runtime.index('bash docker/tests/workspace-bootstrap-smoke.sh'))
        self.assertLess(startup.index('bash .github/scripts/prepare-isolation-runner.sh'),
                        startup.index('python3 docker/tests/packaging-smoke.py'))


if __name__ == '__main__':
    unittest.main()
