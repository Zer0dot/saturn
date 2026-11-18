#!/usr/bin/env python3
"""Exercise native dependency selection and the commands selected by CI."""
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('checks', ROOT / 'scripts/check.py')
checks = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checks)


class Selection(unittest.TestCase):
    def test_client_does_not_rebuild_independent_cargo_roots(self):
        plan = checks.affected(['crates/saturn-app-client/src/components/button.rs'])
        self.assertEqual(plan['packages'], ['saturn-app-client'])
        self.assertEqual(plan['configs'], ['default', 'open', 'production-hosted', 'production-open'])
        self.assertFalse(any(plan[key] for key in ('runtime', 'macos', 'isolation', 'harness')))

    def test_auth_reaches_actual_transitive_dependents(self):
        plan = checks.affected(['crates/saturn-app-auth/src/lib.rs'])
        self.assertEqual(set(plan['packages']), {'saturn-app-auth', 'saturn-app-server', 'saturn-app-edge'})
        self.assertEqual(plan['configs'], ['default', 'open'])

    def test_spliced_tailnet_source_reaches_native_security_consumers(self):
        plan = checks.affected(['crates/saturn-selfhost/src/tailnet.rs'])
        self.assertEqual(plan['packages'], ['saturn-selfhost'])
        self.assertTrue(all(plan[key] for key in ('runtime', 'macos', 'isolation')))

    def test_native_runtime_retains_both_platform_boundaries(self):
        plan = checks.affected(['saturn/src/workspace.rs'])
        self.assertEqual(plan['packages'], [])
        self.assertTrue(all(plan[key] for key in ('runtime', 'macos', 'isolation')))
        self.assertFalse(plan['harness'])

    def test_public_runtime_contract_reaches_client_and_harness(self):
        plan = checks.affected(['saturn/src/api/messages.rs'])
        self.assertEqual(plan['packages'], ['saturn-app-client'])
        self.assertTrue(plan['runtime'] and plan['harness'])

    def test_runtime_pinned_client_fixture_runs_the_runtime_pin(self):
        plan = checks.affected([checks.RUNTIME_PINNED_FIXTURE])
        self.assertIn('saturn-app-client', plan['packages'])
        self.assertTrue(plan['runtime'])
        self.assertTrue((ROOT / checks.RUNTIME_PINNED_FIXTURE).is_file())

    def test_harness_is_a_separate_cargo_root(self):
        plan = checks.affected(['harness/src/lib.rs'])
        self.assertTrue(plan['harness'])
        self.assertFalse(plan['runtime'])
        self.assertEqual(plan['packages'], [])

    def test_supervisor_changes_run_the_packaged_runtime_boundary(self):
        plan = checks.affected(['crates/saturn-supervisor/src/router.rs'])
        self.assertEqual(plan['packages'], ['saturn-supervisor'])
        self.assertTrue(plan['runtime'] and plan['isolation'])
        self.assertFalse(plan['harness'])

    def test_unknown_workflow_shared_or_empty_diff_fails_wide(self):
        for paths in ([], ['.github/workflows/ci.yml'], ['rust-toolchain.toml'], ['new-component/source.rs'],
                      ['scripts/new-tool.py'], ['.github/scripts/new-step.sh'], ['docs/diagram.svg']):
            with self.subTest(paths=paths):
                plan = checks.affected(paths)
                self.assertEqual(len(plan['packages']), 6)
                self.assertTrue(all(plan[key] for key in ('runtime', 'macos', 'isolation', 'harness')))

    def test_cargo_lock_changes_reach_the_entire_containing_workspace(self):
        plan = checks.affected(['Cargo.lock'])
        self.assertEqual(len(plan['packages']), 6)
        # The runtime boundary builds the supervisor and app server against it.
        self.assertTrue(plan['runtime'])
        self.assertFalse(plan['harness'])

    def test_deletions_and_cross_component_renames_are_literal_and_nul_safe(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            def git(*args):
                return subprocess.check_output(['git', *args], cwd=root, stderr=subprocess.DEVNULL)
            git('init', '-q')
            git('config', 'user.email', 'test@example.invalid')
            git('config', 'user.name', 'test')
            source = root / 'crates/saturn-app-client/src/space\nand tab\t.rs'
            source.parent.mkdir(parents=True)
            source.write_text('example')
            deleted = root / 'harness/src/removed.rs'
            deleted.parent.mkdir(parents=True)
            deleted.write_text('removed')
            git('add', '.')
            git('commit', '-qm', 'base')
            destination = root / 'saturn/src/moved.rs'
            destination.parent.mkdir(parents=True)
            source.rename(destination)
            deleted.unlink()
            paths = checks.changed_paths('HEAD', root=root)
            self.assertEqual(set(paths), {'crates/saturn-app-client/src/space\nand tab\t.rs',
                                         'harness/src/removed.rs', 'saturn/src/moved.rs'})
            plan = checks.affected(paths)
            self.assertTrue(plan['runtime'] and plan['harness'])
            self.assertEqual(plan['packages'], ['saturn-app-client'])

    def test_missing_diff_reference_cannot_skip_native_jobs(self):
        with patch.object(checks, 'changed_paths', side_effect=subprocess.CalledProcessError(128, 'git')):
            self.assertEqual(checks.selection('missing'), checks.affected([]))


ALL = ['saturn-app-auth', 'saturn-app-client', 'saturn-app-edge', 'saturn-app-server',
       'saturn-selfhost', 'saturn-supervisor']
EVERY = (ALL, True, True, True, True)
PLAN_ONLY = ([], False, False, False, False)
SELFHOST = (['saturn-selfhost'], False, False, False, False)
# path -> (packages, runtime, macos, harness, isolation). One row per CONSUMERS
# entry (checked below), plus unknown paths, which select everything.
PATH_MAP = {
    'scripts/check.py': EVERY,
    '.github/workflows/ci.yml': EVERY,
    'rust-toolchain.toml': EVERY,
    '.github/scripts/install-test-caddy.sh': (ALL, True, False, False, False),
    '.github/scripts/runtime-boundary.sh': ([], True, False, False, False),
    '.github/scripts/prepare-isolation-runner.sh': ([], True, False, False, True),
    'docker/rtk/install.sh': (['saturn-selfhost'], True, False, False, True),
    'docker/tests/fixtures/pre-user-store/skills/fixture-skill/SKILL.md': (['saturn-selfhost'], True, False, False, True),
    '.dockerignore': ([], True, False, False, True),
    'Caddyfile': (['saturn-selfhost'], True, False, False, False),
    'Caddyfile.prod': (['saturn-selfhost'], True, False, False, False),
    'docs/production-ui/navigation.md': PLAN_ONLY,
    'README.md': PLAN_ONLY,
    'AGENTS.md': PLAN_ONLY,
    'selfhost/README.md': PLAN_ONLY,
    'claude-memory/SUMMARY.md': PLAN_ONLY,
    'selfhost/package/verify-stack.py': SELFHOST,
    'selfhost/package/homebrew/Formula/saturn.rb': SELFHOST,
    'dev.sh': SELFHOST,
    'run.sh': SELFHOST,
    'scripts/lib/tenant-env.sh': SELFHOST,
    'scripts/fly/update-machines.sh': SELFHOST,
    'scripts/desloppify_i_update_machines_test.py': SELFHOST,
    'LICENSE': PLAN_ONLY,
    '.gitignore': PLAN_ONLY,
    'Dockerfile': PLAN_ONLY,
    'fly.edge.toml': PLAN_ONLY,
    'fly.tenant.toml': PLAN_ONLY,
    '.github/workflows/nightly.yml': PLAN_ONLY,
    '.github/scripts/candidate-source-gate.py': PLAN_ONLY,
    '.github/scripts/ci-image-contract.py': PLAN_ONLY,
    '.github/scripts/ci-image-contract-test.py': PLAN_ONLY,
    '.github/scripts/ci-workflow-concurrency-test.py': PLAN_ONLY,
    '.github/scripts/selfhost-promote.py': PLAN_ONLY,
    '.github/scripts/test-ci-plan.py': PLAN_ONLY,
    '.github/scripts/test-prepare-isolation-runner.py': PLAN_ONLY,
    '.github/scripts/test-selfhost-promote.py': PLAN_ONLY,
    '.github/scripts/test-tenant-ui-features.py': PLAN_ONLY,
    'scripts/ui-production-smoke.cjs': PLAN_ONLY,
    'scripts/test-ui-runtime-paths.py': PLAN_ONLY,
    'scripts/test_ui_production_server.py': PLAN_ONLY,
    'scripts/serve-ui-production-test.py': PLAN_ONLY,
    'scripts/run-ui-runtime-smoke.py': PLAN_ONLY,
    'scripts/export-ui-runtime-site.py': PLAN_ONLY,
    'scripts/seed-ui-configuration-fixtures.py': PLAN_ONLY,
    'scripts/fixtures/ui-runtime-daily-retry.json': PLAN_ONLY,
    'scripts/merge-legacy-identity.sh': PLAN_ONLY,
    'scripts/migrate.sh': PLAN_ONLY,
    'scripts/provision-tenant.sh': PLAN_ONLY,
    'scripts/recover-tenant-dbs.sh': PLAN_ONLY,
    'scripts/rollout-auth-hardening.sh': PLAN_ONLY,
    'scripts/sync-tenant-env.sh': PLAN_ONLY,
    'new-top-level/file.txt': EVERY,
    'scripts/new-tool.sh': EVERY,
}


class PathMap(unittest.TestCase):
    def test_each_path_selects_exactly_its_consumers(self):
        for path, (packages, *jobs) in PATH_MAP.items():
            with self.subTest(path=path):
                plan = checks.affected([path])
                self.assertEqual(plan['packages'], packages)
                self.assertEqual([plan[key] for key in ('runtime', 'macos', 'harness', 'isolation')], jobs)

    def test_every_consumer_rule_has_a_row(self):
        first = {path: next((pattern for pattern, _ in checks.CONSUMERS
                             if checks.fnmatchcase(path, pattern)), None) for path in PATH_MAP}
        for pattern, _ in checks.CONSUMERS:
            with self.subTest(pattern=pattern):
                self.assertIn(pattern, first.values())

    def test_plan_only_paths_run_no_native_job(self):
        plan = checks.affected(['docs/runtime/bash-rtk.md', 'scripts/ui-shell-smoke.cjs',
                                '.github/workflows/demo-browser.yml'])
        self.assertEqual((plan['packages'], plan['configs']), ([], []))

    def test_a_plan_only_path_never_narrows_a_real_change(self):
        plan = checks.affected(['README.md', 'saturn/src/workspace.rs'])
        self.assertTrue(plan['runtime'] and plan['macos'] and plan['isolation'])
        plan = checks.affected(['scripts/ui-shell-smoke.cjs', 'new-component/source.rs'])
        self.assertTrue(all(plan[key] for key in ('runtime', 'macos', 'isolation', 'harness')))

    def test_runtime_manifest_reaches_the_harness_genai_pin(self):
        plan = checks.affected(['saturn/Cargo.toml'])
        self.assertTrue(plan['runtime'] and plan['harness'])

    def test_ci_calls_no_local_workflow_or_action(self):
        # Other workflows are plan-only because no CI job executes them.
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        self.assertNotRegex(workflow, r'uses:\s*\./')


def cargo_path_dependencies():
    # Cargo's own view of the workspace, independent of workspace_graph's parse.
    metadata = json.loads(subprocess.check_output(
        ['cargo', 'metadata', '--no-deps', '--format-version', '1'], cwd=ROOT,
        env={**os.environ, 'RUSTUP_TOOLCHAIN': os.environ.get('RUSTUP_TOOLCHAIN', 'stable')}))
    by_directory = {Path(package['manifest_path']).parent: package['name'] for package in metadata['packages']}
    return {package['name']: {by_directory[Path(dependency['path'])] for dependency in package['dependencies']
                              if Path(dependency.get('path', '/')) in by_directory}
            for package in metadata['packages']}


class NativeBuilds(unittest.TestCase):
    def test_workspace_graph_matches_cargo_path_dependencies(self):
        _, dependencies = checks.workspace_graph()
        self.assertEqual(dependencies, cargo_path_dependencies())

    def test_runtime_boundary_builds_are_found(self):
        builds = checks.native_builds(*checks.workspace_graph())
        self.assertLessEqual({'saturn-supervisor', 'saturn-app-server', 'saturn-app-auth'}, builds['runtime'])

    def test_every_built_package_and_its_path_dependencies_select_the_building_job(self):
        cargo = cargo_path_dependencies()
        members, dependencies = checks.workspace_graph()
        builds = checks.native_builds(members, dependencies)
        for flag, built in builds.items():
            closure, pending = set(built), list(built)
            while pending:
                for dependency in cargo[pending.pop()] - closure:
                    closure.add(dependency)
                    pending.append(dependency)
            for package in sorted(closure):
                with self.subTest(job=flag, package=package):
                    manifest = (members[package][0] / 'Cargo.toml').relative_to(ROOT.resolve())
                    self.assertTrue(checks.affected([str(manifest)])[flag])

    def test_a_new_build_in_a_gated_job_script_selects_that_job(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / 'Cargo.toml').write_text((ROOT / 'Cargo.toml').read_text())
            for manifest in ROOT.glob('crates/*/Cargo.toml'):
                target = root / manifest.relative_to(ROOT)
                target.parent.mkdir(parents=True)
                target.write_text(manifest.read_text())
            scripts = root / '.github/scripts'
            scripts.mkdir(parents=True)
            (scripts / 'outer.sh').write_text('bash .github/scripts/inner.sh\n')
            (scripts / 'inner.sh').write_text('cargo build \\\n  -p saturn-app-edge --release\n')
            (root / '.github/workflows').mkdir()
            (root / '.github/workflows/ci.yml').write_text(
                "on: pull_request\njobs:\n"
                "  plan:\n    runs-on: ubuntu-latest\n"
                "  workspace:\n    if: needs.plan.outputs.configs != '[]'\n"
                "    steps:\n      - run: cargo test -p saturn-app-client\n"
                "  isolation-startup:\n    if: needs.plan.outputs.isolation == 'true'\n"
                "    steps:\n      - run: bash .github/scripts/outer.sh\n")
            builds = checks.native_builds(*checks.workspace_graph(root), root)
            self.assertEqual(builds['isolation'], {'saturn-app-edge', 'saturn-app-auth'})
            self.assertEqual(builds['runtime'], set())
            self.assertTrue(checks.affected(['crates/saturn-app-auth/src/lib.rs'], root)['isolation'])
            self.assertFalse(checks.affected(['crates/saturn-app-client/src/lib.rs'], root)['isolation'])


class CacheKeys(unittest.TestCase):
    def test_actual_shared_key_partitions_auth_and_build_artifacts(self):
        # rust-cache ignores `key` when `shared-key` is supplied. Lint metadata
        # must not win the immutable entry intended for linked test libraries.
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        blocks = re.findall(r'- uses: Swatinem/rust-cache@v2\n        with:\n((?:          .*\n)+)', workflow)
        partitions = [block for block in blocks if 'shared-key: runtime-${{' in block]
        self.assertEqual(len(partitions), 2)  # PR consumer and main producer.
        consumer = "runtime-${{ matrix.auth }}-${{ matrix.mode == 'lint' && 'lint' || 'tests' }}"
        producer = 'runtime-${{ matrix.auth }}-${{ matrix.kind }}'
        self.assertTrue(any('shared-key: ' + consumer in block for block in partitions))
        self.assertTrue(any('shared-key: ' + producer in block for block in partitions))
        for block in partitions:
            self.assertNotRegex(block, r'(?m)^\s+key:')


class Commands(unittest.TestCase):
    def test_runtime_target_discovery_includes_future_integration_targets(self):
        metadata = {'packages': [{'targets': [
            {'name': 'platform', 'kind': ['test']}, {'name': 'new_security', 'kind': ['test']},
            {'name': 'api_rest', 'kind': ['test']}, {'name': 'saturn', 'kind': ['lib']}]}]}
        with patch.object(checks.subprocess, 'check_output', return_value=json.dumps(metadata)), patch.object(checks, 'run') as run:
            checks.runtime('tests', 'open')
        self.assertEqual(run.call_args_list[0].args[0], [
            'cargo', 'test', '--no-default-features',
            '--test', 'api_rest', '--test', 'new_security'])
        self.assertEqual(run.call_count, 1)

    def test_each_auth_keeps_unit_binary_and_documentation_tests(self):
        for auth in ('hosted', 'open'):
            with self.subTest(auth=auth), patch.object(checks, 'run') as run:
                checks.runtime('unit', auth)
                flags = [] if auth == 'hosted' else ['--no-default-features']
                self.assertEqual([call.args[0] for call in run.call_args_list], [
                    ['cargo', 'test', '--lib', '--bins', *flags],
                    ['cargo', 'test', '--doc', *flags]])

    def test_each_auth_lint_lane_retains_strict_all_target_checks(self):
        for auth in ('hosted', 'open'):
            with self.subTest(auth=auth), patch.object(checks, 'run') as run:
                checks.runtime('lint', auth)
                self.assertEqual(run.call_args_list[0].args[0], ['cargo', 'fmt', '--check'])
                expected = ['cargo', 'clippy', '--all-targets']
                if auth == 'open':
                    expected.append('--no-default-features')
                self.assertEqual(run.call_args_list[1].args[0], expected + ['--', '-D', 'warnings'])

    def test_native_command_failure_propagates_instead_of_becoming_success(self):
        with patch.object(checks.subprocess, 'run', side_effect=subprocess.CalledProcessError(7, 'cargo')) as run, patch('sys.stdout', new_callable=io.StringIO):
            with self.assertRaises(subprocess.CalledProcessError):
                checks.runtime('lint', 'open')
            self.assertTrue(run.call_args.kwargs['check'])

    def test_captured_test_failure_keeps_diagnostics_and_propagates(self):
        error = subprocess.CalledProcessError(7, 'fixture', output='actual failed assertion\n')
        with patch.object(checks.subprocess, 'run', side_effect=error), patch('sys.stdout', new_callable=io.StringIO) as output:
            with self.assertRaises(subprocess.CalledProcessError) as raised:
                checks.run(['fixture'], stdout=subprocess.PIPE, text=True)
            self.assertIs(raised.exception, error)
            self.assertIn('actual failed assertion', output.getvalue())

    def test_cap_keeps_the_exact_existing_oracle(self):
        result = subprocess.CompletedProcess([], 0, stdout=f'test {checks.CAP} ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored;')
        with patch.object(checks, 'run', return_value=result) as run, patch('sys.stdout', new_callable=io.StringIO):
            checks.runtime('cap', 'open')
        self.assertEqual(run.call_args.args[0], ['cargo', 'test', '--test', 'platform', '--no-default-features', checks.CAP, '--', '--exact'])
        with patch.object(checks, 'run', return_value=subprocess.CompletedProcess([], 0, stdout='0 tests')), patch('sys.stdout', new_callable=io.StringIO):
            with self.assertRaises(AssertionError):
                checks.runtime('cap', 'hosted')

    def test_workspace_configurations_retain_native_and_wasm_checks(self):
        for config in ('default', 'open', 'production-hosted', 'production-open'):
            with self.subTest(config=config), patch.object(checks, 'run') as run:
                checks.workspace(config, ['saturn-app-client'])
                commands = [call.args[0] for call in run.call_args_list]
                self.assertTrue(any(command[:2] == ['cargo', 'test'] for command in commands))
                self.assertTrue(any('--target' in command and 'wasm32-unknown-unknown' in command for command in commands))
                self.assertTrue(all(command[-3:] == ['--', '-D', 'warnings'] for command in commands if command[1] == 'clippy'))
                if config in ('open', 'production-open'):
                    self.assertTrue(all('--no-default-features' in command for command in commands))

    def test_open_server_is_not_dropped_when_frontend_is_unaffected(self):
        with patch.object(checks, 'run') as run:
            checks.workspace('open', ['saturn-app-server'])
        commands = [call.args[0] for call in run.call_args_list]
        self.assertEqual(len(commands), 2)
        self.assertTrue(all('saturn-app-server' in command and '--no-default-features' in command for command in commands))


class PlatformShards(unittest.TestCase):
    def names(self):
        return [checks.CAP, 'prefix', 'prefix_extended', *[f'future_security_{i}' for i in range(30)]]

    def test_partitions_are_disjoint_exhaustive_and_include_future_cases(self):
        names = self.names()
        left = set(checks.platform_shard(names, 0))
        right = set(checks.platform_shard(names, 1))
        self.assertFalse(left & right)
        self.assertEqual(left | right, set(names) - {checks.CAP})

    def test_invalid_registry_or_empty_partition_cannot_pass(self):
        for names, index in (([], 0), (['missing_cap'], 0), ([checks.CAP, checks.CAP], 0),
                             ([checks.CAP], 0), (self.names(), 2)):
            with self.subTest(names=names, index=index), self.assertRaises(AssertionError):
                checks.platform_shard(names, index)

    def exercise(self, auth, index, output=None, listing=None):
        names = self.names()
        selected = checks.platform_shard(names, index)
        artifact = {'reason': 'compiler-artifact', 'target': {'name': 'platform', 'kind': ['test']},
                    'profile': {'test': True}, 'executable': '/fixture/platform'}
        compiled = subprocess.CompletedProcess([], 0, stdout=json.dumps(artifact))
        result = subprocess.CompletedProcess([], 0, stdout=output if output is not None else
                                             ''.join(f'test {name} ... ok\n' for name in selected))
        registry = listing if listing is not None else ''.join(f'{name}: test\n' for name in names)
        with patch.object(checks, 'run', side_effect=[compiled, result]) as run, patch.object(
                checks.subprocess, 'check_output', return_value=registry), patch('sys.stdout', new_callable=io.StringIO):
            checks.runtime(f'platform-{index}', auth)
        return run.call_args_list, selected

    def test_each_auth_runs_exact_assigned_cases_with_normal_cargo_environment(self):
        for auth in ('hosted', 'open'):
            for index in (0, 1):
                with self.subTest(auth=auth, index=index):
                    calls, selected = self.exercise(auth, index)
                    flags = [] if auth == 'hosted' else ['--no-default-features']
                    self.assertEqual(calls[0].args[0], ['cargo', 'test', '--test', 'platform', *flags,
                                                      '--no-run', '--message-format=json'])
                    self.assertEqual(calls[1].args[0], ['cargo', 'test', '--test', 'platform', *flags,
                                                      '--', '--exact', '--color', 'never', *selected])

    def test_zero_or_partial_execution_and_unknown_listing_fail_closed(self):
        for output, listing in (('running 0 tests\n', None), ('test prefix ... ok\n', None),
                                (None, 'unexpected registry format')):
            with self.subTest(output=output, listing=listing), self.assertRaises(AssertionError):
                self.exercise('hosted', 0, output=output, listing=listing)


class BoundaryCommands(unittest.TestCase):
    def exercise(self, auth, fail=False, probe=None):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            tool = root / 'tool'
            tool.write_text('''#!/usr/bin/python3
import json, os, sys
from pathlib import Path
name = Path(sys.argv[0]).name
with open(os.environ['TRACE'], 'a') as stream:
    stream.write(json.dumps([name, sys.argv[1:], os.environ.get('SATURN_DOMAIN_TEST_BINARY'), os.environ.get('SATURN_DOMAIN_UNIT_BINARY'), os.environ.get('SATURN_RUNTIME_BINARY'), os.environ.get('SATURN_SUPERVISOR_BINARY'), os.environ.get('SATURN_APP_SERVER_BINARY')]) + '\\n')
if name == 'sudo' and sys.argv[1] == 'env':
    os.execvp('env', ['env', *sys.argv[2:]])
if name == 'bash' and 'workspace-bootstrap-smoke.sh' in sys.argv[1] and os.environ.get('FAIL_PROBE') == 'workspace':
    sys.exit(8)
if name == 'cargo':
    if os.environ.get('FAIL_PROBE') == 'userns' and 'target_shell' in sys.argv:
        sys.exit(8)
    if os.environ.get('FAIL_CARGO') == '1':
        sys.exit(7)
    if sys.argv[1] == 'build':
        built = next((name for name in ('saturn-supervisor', 'saturn-app-server') if name in sys.argv), 'saturn')
        fixture = {'saturn-supervisor': '/fixture/supervisor', 'saturn-app-server': '/fixture/app-server', 'saturn': '/fixture/runtime'}[built]
        print(json.dumps({'reason': 'compiler-artifact', 'target': {'name': built, 'kind': ['bin']}, 'profile': {'test': False}, 'executable': fixture}))
        sys.exit(0)
    unit = '--lib' in sys.argv
    print(json.dumps({'reason': 'compiler-artifact', 'target': {'name': 'saturn' if unit else 'managed_domain', 'kind': ['lib'] if unit else ['test']}, 'profile': {'test': True}, 'executable': '/fixture/unit' if unit else '/fixture/domain'}))
''')
            tool.chmod(0o755)
            for name in ('bash', 'sudo', 'cargo', 'python3'):
                (root / name).symlink_to(tool)
            trace = root / 'trace'
            result = subprocess.run(['/bin/bash', '.github/scripts/runtime-boundary.sh'], cwd=ROOT,
                                    env={**os.environ, 'PATH': str(root) + ':' + os.environ['PATH'],
                                         'AUTH': auth, 'TRACE': str(trace), 'FAIL_CARGO': '1' if fail else '0',
                                         'FAIL_PROBE': probe or '',
                                         'CARGO_PROFILE_DEV_DEBUG': '0', 'CARGO_PROFILE_TEST_DEBUG': '0'},
                                    capture_output=True, text=True)
            calls = [json.loads(line) for line in trace.read_text().splitlines()] if trace.exists() else []
            return result, calls

    def test_hosted_executes_actual_userns_and_packaged_unit_entrypoints(self):
        result, calls = self.exercise('hosted')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(any(name == 'cargo' and '--test' in args and 'target_shell' in args for name, args, *_ in calls))
        self.assertTrue(any(name == 'sudo' and args[0] == 'env' and 'SATURN_REQUIRE_USERNS_TEST=1' in args for name, args, *_ in calls))
        packaged = [call for call in calls if call[0] == 'python3']
        self.assertEqual(packaged, [['python3', ['docker/tests/packaging-smoke.py'], '/fixture/domain', '/fixture/unit', '/fixture/runtime', '/fixture/supervisor', '/fixture/app-server']])
        app_server = [args for name, args, *_ in calls if name == 'cargo' and 'saturn-app-server' in args]
        self.assertEqual(len(app_server), 1)
        self.assertNotIn('--no-default-features', app_server[0])

    def test_open_keeps_network_prerequisites_and_no_default_features(self):
        result, calls = self.exercise('open')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(any(name == 'sudo' and args == ['modprobe', 'tun'] for name, args, *_ in calls))
        cargo = [args for name, args, *_ in calls if name == 'cargo']
        self.assertEqual([args[0] for args in cargo], ['test', 'build', 'build', 'build'])
        for args in cargo[:2] + cargo[3:]:
            self.assertIn('--no-default-features', args)
        self.assertEqual(cargo[2][:3], ['build', '-p', 'saturn-supervisor'])
        self.assertEqual(cargo[3][:3], ['build', '-p', 'saturn-app-server'])
        self.assertEqual([call for call in calls if call[0] == 'python3'],
                         [['python3', ['docker/tests/packaging-smoke.py'], '/fixture/domain', None, '/fixture/runtime', '/fixture/supervisor', '/fixture/app-server']])

    def test_hosted_packaged_proof_survives_earlier_probe_failure(self):
        for probe in ('workspace', 'userns'):
            with self.subTest(probe=probe):
                result, calls = self.exercise('hosted', probe=probe)
                self.assertNotEqual(result.returncode, 0)
                self.assertTrue(any(name == 'cargo' and 'target_shell' in args for name, args, *_ in calls))
                self.assertEqual([call for call in calls if call[0] == 'python3'],
                                 [['python3', ['docker/tests/packaging-smoke.py'], '/fixture/domain', '/fixture/unit', '/fixture/runtime', '/fixture/supervisor', '/fixture/app-server']])

    def test_compiler_pipeline_failure_cannot_be_reported_as_boundary_success(self):
        for auth in ('hosted', 'open'):
            with self.subTest(auth=auth):
                result, calls = self.exercise(auth, fail=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(any(call[0] == 'python3' for call in calls))

    def test_unknown_auth_fails_before_provisioning(self):
        result, calls = self.exercise('unknown')
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(calls, [])


if __name__ == '__main__':
    unittest.main()
