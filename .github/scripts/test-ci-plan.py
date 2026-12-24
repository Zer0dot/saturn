#!/usr/bin/env python3
"""Exercise native dependency selection and the commands selected by CI."""
import ast
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location('checks', ROOT / 'scripts/check.py')
checks = importlib.util.module_from_spec(spec)
spec.loader.exec_module(checks)



def caller_lines(path, lines):
    """Record every line of `path` on the current call stack (the call sites a mock was reached from)."""
    frame = sys._getframe(1)
    while frame:
        if Path(frame.f_code.co_filename).resolve() == path.resolve():
            lines.add(frame.f_lineno)
        frame = frame.f_back


def process_call_sites(path, functions, direct):
    """Lines of calls in `functions` of `path` that start a process: `direct` calls, and calls of
    module functions that (transitively) make one."""
    tree = ast.parse(path.read_text())
    defined = {node.name: node for node in tree.body if isinstance(node, ast.FunctionDef)}
    calls = lambda node: [call for call in ast.walk(node) if isinstance(call, ast.Call)]
    starters = set(direct)
    while True:
        more = {name for name, node in defined.items() if name not in starters
                and any(ast.unparse(call.func) in starters for call in calls(node))}
        if not more:
            break
        starters |= more
    return sorted({(call.lineno, call.end_lineno) for name in functions for call in calls(defined[name])
                   if ast.unparse(call.func) in starters})

# Words that would start a Rust or other build toolchain (the stub image has none; this pins argv too).
BUILD_WORD = re.compile(r'cargo|rustc|rustup|(^|/)(make|just|node|npm|npx)$')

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
        for path in ('saturn/src/api/messages.rs', 'saturn/src/events.rs', 'saturn/src/events/bus.rs'):
            with self.subTest(path=path):
                plan = checks.affected([path])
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
        self.assertEqual(plan['packages'], ['saturn-selfhost', 'saturn-supervisor'])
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


class MacosSelection(unittest.TestCase):
    def test_unrelated_runtime_path_skips_macos_on_pull_requests(self):
        for path in ('saturn/src/scheduler.rs', 'saturn/migrations/001_initial.sql',
                     'saturn/tests/schedules/main.rs'):
            with self.subTest(path=path):
                plan = checks.affected([path])
                self.assertTrue(plan['runtime'] and plan['isolation'])
                self.assertFalse(plan['macos'])

    def test_paths_the_macos_tests_exercise_select_macos(self):
        for path in ('saturn/src/workspace.rs', 'saturn/src/lifecycle.rs', 'saturn/src/tools/read_file.rs',
                     'saturn/src/tools/agent_fs.rs', 'saturn/tests/agents/lifecycle.rs', 'saturn/tests/common/mod.rs',
                     'saturn/Cargo.toml', 'saturn/Cargo.lock', 'rust-toolchain.toml', '.github/workflows/ci.yml',
                     'scripts/check.py'):
            with self.subTest(path=path):
                self.assertTrue(checks.affected([path])['macos'])

    def test_platform_cfg_or_deleted_runtime_sources_select_macos(self):
        self.assertTrue(checks.affected(['saturn/src/tools/bash.rs'])['macos'])
        self.assertTrue(checks.affected(['saturn/src/removed_since_base.rs'])['macos'])
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / 'saturn/src/new.rs'
            source.parent.mkdir(parents=True)
            source.write_text('#[cfg(target_os = "macos")]\nfn only_on_mac() {}\n')
            self.assertTrue(checks.macos_input('saturn/src/new.rs', root))
            source.write_text('fn everywhere() {}\n')
            self.assertFalse(checks.macos_input('saturn/src/new.rs', root))

    def test_main_push_always_selects_macos(self):
        for paths in (['saturn/src/scheduler.rs'], ['README.md'], ['crates/saturn-app-client/src/lib.rs']):
            with self.subTest(paths=paths):
                self.assertFalse(checks.affected(paths)['macos'])
                self.assertTrue(checks.affected(paths, push=True)['macos'])
        with patch.object(checks, 'changed_paths', return_value=['saturn/src/scheduler.rs']):
            self.assertTrue(checks.selection('base', 'head', 'push')['macos'])
            self.assertFalse(checks.selection('base', 'head', 'pull_request')['macos'])

    def test_ci_passes_the_event_to_the_plan(self):
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        self.assertIn('          EVENT: ${{ github.event_name }}\n', workflow)
        self.assertIn('python3 scripts/check.py plan --base "$BASE" --head "$HEAD" --event "$EVENT"\n', workflow)

    def test_every_macos_job_test_lives_in_a_macos_input(self):
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        job = workflow.split('  runtime-macos-workspace:\n', 1)[1].split('\n  # ', 1)[0]
        filters = re.findall(r'- run: cargo test (--lib|--test agents) (\S+)', job)
        self.assertEqual(len(filters), 6)
        for kind, name in filters:
            with self.subTest(name=name):
                if name == 'tools::protected_build':
                    self.assertEqual(kind, '--lib')
                    sources = list((ROOT / 'saturn/src/tools/protected_build').glob('*.rs'))
                    self.assertTrue(sources)
                    for source in sources:
                        self.assertTrue(checks.macos_input(source.relative_to(ROOT).as_posix()))
                    continue
                module = [part for part in name.split('::')[:-1] if part != 'tests']
                base = 'saturn/src' if kind == '--lib' else 'saturn/tests/agents'
                candidates = [f'{base}/{"/".join(module)}.rs', f'{base}/{"/".join(module)}/mod.rs']
                source = next(path for path in candidates if (ROOT / path).is_file())
                self.assertIn(f'fn {name.split("::")[-1]}(', (ROOT / source).read_text())
                self.assertTrue(any(checks.fnmatchcase(source, pattern) for pattern in checks.MACOS_INPUTS))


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
    'docs/runtime/bash-rtk.md': PLAN_ONLY,
    'selfhost/package/verify-stack.py': SELFHOST,
    'selfhost/package/homebrew/Formula/saturn.rb': SELFHOST,
    'dev.sh': SELFHOST,
    'run.sh': SELFHOST,
    'scripts/lib/tenant-env.sh': SELFHOST,
    'scripts/fly/update-machines.sh': SELFHOST,
    'scripts/test_update_machines.py': SELFHOST,
    'LICENSE': PLAN_ONLY,
    '.gitignore': PLAN_ONLY,
    'Dockerfile': PLAN_ONLY,
    'fly.edge.toml': PLAN_ONLY,
    'fly.tenant.toml': PLAN_ONLY,
    '.github/workflows/nightly.yml': PLAN_ONLY,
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
    'scripts/migrate.sh': PLAN_ONLY,
    'scripts/provision-tenant.sh': PLAN_ONLY,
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

    def test_runtime_boundary_builds_are_found_and_every_form_is_recognized(self):
        builds, _, unrecognized = checks.native_builds(*checks.workspace_graph())
        self.assertEqual(unrecognized, [], 'teach scripts/check.py NativeScan this form, or use cargo -p')
        self.assertLessEqual({'saturn-supervisor', 'saturn-app-server', 'saturn-app-auth'}, builds['runtime'])

    def test_every_built_package_and_its_path_dependencies_select_the_building_job(self):
        cargo = cargo_path_dependencies()
        members, dependencies = checks.workspace_graph()
        builds, _, _ = checks.native_builds(members, dependencies)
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

    def scan(self, job, files=(), header=''):
        """native_builds over a fixture repo: the real manifests, one gated job and extra files."""
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        for manifest in [ROOT / 'Cargo.toml', ROOT / 'saturn/Cargo.toml', ROOT / 'harness/Cargo.toml',
                         *ROOT.glob('crates/*/Cargo.toml')]:
            target = root / manifest.relative_to(ROOT)
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(manifest.read_text())
        for path, content in files:
            (root / path).parent.mkdir(parents=True, exist_ok=True)
            (root / path).write_text(content)
        (root / '.github/workflows').mkdir(parents=True, exist_ok=True)
        (root / '.github/workflows/ci.yml').write_text(
            f"on: pull_request\n{header}jobs:\n"
            "  plan:\n    runs-on: ubuntu-latest\n    outputs:\n"
            + ''.join(f"      {name}: ${{{{ steps.plan.outputs.{name} }}}}\n" for name in checks.PLAN_OUTPUTS) +
            "  workspace:\n    if: needs.plan.outputs.configs != '[]'\n"
            "    steps:\n      - run: cargo test -p saturn-app-client\n"
            f"  native:\n    if: needs.plan.outputs.isolation == 'true'\n{job}")
        return root, *checks.native_builds(*checks.workspace_graph(root), root)

    def test_a_new_build_in_a_gated_job_script_selects_that_job(self):
        root, builds, _, unrecognized = self.scan(
            "    steps:\n      - run: bash .github/scripts/outer.sh\n",
            [('.github/scripts/outer.sh', 'bash "$(dirname "$0")/inner.sh"\ncargo test -p saturn-app-auth\n'),
             ('.github/scripts/inner.sh', "cargo build \\\n    -p 'saturn-app-edge' --no-default-features\n"
                                          "(\n  cd saturn || exit 1\n  cargo test --lib\n)\n")])
        self.assertEqual(unrecognized, [])
        self.assertEqual(builds['isolation'], {'saturn-app-edge', 'saturn-app-auth'})
        self.assertEqual(builds['runtime'], set())
        self.assertTrue(checks.affected(['crates/saturn-app-auth/src/lib.rs'], root)['isolation'])
        self.assertFalse(checks.affected(['crates/saturn-app-client/src/lib.rs'], root)['isolation'])

    def test_member_manifest_path_and_independent_roots_are_recognized(self):
        _, builds, _, unrecognized = self.scan(
            "    defaults:\n      run:\n        working-directory: harness\n"
            "    steps:\n      - run: cargo test\n"
            "      - working-directory: ${{ github.workspace }}\n"
            "        run: cargo build --manifest-path crates/saturn-supervisor/Cargo.toml\n")
        self.assertEqual(unrecognized, [])
        self.assertEqual(builds['isolation'], {'saturn-supervisor'})

    def test_an_independent_root_selects_its_job_with_every_member_it_reaches_by_path(self):
        saturn = (ROOT / 'saturn/Cargo.toml').read_text().replace(
            '[dependencies]\n', '[dependencies]\nsaturn-app-auth = { path = "../crates/saturn-app-auth" }\n', 1)
        root, builds, roots, unrecognized = self.scan(
            "    steps:\n      - working-directory: harness\n        run: cargo test\n"
            "      - run: |\n          cd saturn || exit 1\n          cargo test --lib\n",
            [('saturn/Cargo.toml', saturn)])
        self.assertEqual(unrecognized, [])
        self.assertEqual(roots['isolation'], {'saturn', 'harness'})
        self.assertEqual(builds['isolation'], {'saturn-app-auth'})
        self.assertTrue(checks.affected(['crates/saturn-app-auth/src/lib.rs'], root)['isolation'])
        self.assertTrue(checks.affected(['harness/src/lib.rs'], root)['isolation'])
        self.assertFalse(checks.affected(['crates/saturn-app-client/src/lib.rs'], root)['isolation'])

    def test_check_runtime_records_the_saturn_root_and_its_path_dependencies(self):
        # Review round 5: `check.py runtime` runs cargo in saturn/, so it must be read like shell
        # cargo there: the root, every package it reaches by path, and no repo cargo configuration.
        saturn = (ROOT / 'saturn/Cargo.toml').read_text().replace(
            '[dependencies]\n', '[dependencies]\nsaturn-app-edge = { path = "../crates/saturn-app-edge" }\n', 1)
        check = ('scripts/check.py', (ROOT / 'scripts/check.py').read_text())
        job = "    steps:\n      - run: python3 scripts/check.py runtime lint-unit hosted\n"
        root, builds, roots, unrecognized = self.scan(job, [check, ('saturn/Cargo.toml', saturn)])
        self.assertEqual(unrecognized, [])
        self.assertEqual(roots['isolation'], {'saturn'})
        self.assertEqual(builds['isolation'], {'saturn-app-edge'} | builds['isolation'])
        self.assertIn('saturn-app-edge', builds['isolation'])
        self.assertTrue(checks.affected(['crates/saturn-app-edge/src/lib.rs'], root)['isolation'])
        self.assertTrue(checks.affected(['saturn/src/lib.rs'], root)['isolation'])
        *_, unrecognized = self.scan(job, [check, ('saturn/.cargo/config.toml', '[build]\nrustc-wrapper = "x"\n')])
        self.assertTrue(any(re.match(r'^[\w./-]+:\d+: cargo configuration saturn/.cargo/config.toml', entry)
                            for entry in unrecognized), unrecognized)

    def test_the_fixture_workflow_alone_is_accepted(self):
        # Every denial asserted below is caused by its fixture, not by the fixture workflow.
        _, builds, roots, unrecognized = self.scan("    steps:\n      - run: true\n")
        self.assertEqual(unrecognized, [])
        self.assertFalse(any(builds.values()) or any(roots.values()))

    def test_plan_outputs_must_be_exactly_the_six_step_outputs(self):
        # Gates are read as needs.plan.outputs.NAME, so the plan job must pass each through unchanged.
        root, *_ = self.scan("    steps:\n      - run: true\n")
        workflow = root / '.github/workflows/ci.yml'
        text = workflow.read_text()
        for edit in (lambda t: t.replace("      isolation: ${{ steps.plan.outputs.isolation }}\n", ''),
                     lambda t: t.replace("      isolation: ${{ steps.plan.outputs.isolation }}", "      isolation: 'false'"),
                     lambda t: t.replace("steps.plan.outputs.runtime }}", "steps.plan.outputs.macos }}")):
            with self.subTest(edit=edit):
                workflow.write_text(edit(text))
                *_, unrecognized = checks.native_builds(*checks.workspace_graph(root), root)
                self.assertTrue(unrecognized and all(re.match(r'^[\w./-]+:\d+: ', entry) for entry in unrecognized),
                                unrecognized)
                self.assertTrue(any('plan output' in entry for entry in unrecognized), unrecognized)

    def test_each_accepted_form_is_read(self):
        # The grammar today's native jobs use: option-only flag arrays, `cd DIR || exit N`
        # (scoped by subshells and substitutions), working-directory, quoted matrix values,
        # literal repo scripts, allowed actions, and the allowed Python entry points.
        script = ("#!/usr/bin/env bash\nset -euo pipefail\nflags=()\nflags+=(--no-default-features)\n"
                  'cargo build -p saturn-app-edge "${flags[@]}"\n'
                  "x=$(cd harness || exit 1; echo)\n"
                  "(\n  cd saturn || exit 1\n  cargo test --lib\n)\n")
        root, builds, roots, unrecognized = self.scan(
            "    runs-on: ubuntu-latest\n    timeout-minutes: 30\n"
            "    strategy:\n      fail-fast: false\n      matrix:\n        auth: [hosted, open]\n"
            "    steps:\n      - uses: actions/checkout@v4\n      - uses: dtolnay/rust-toolchain@stable\n"
            "      - working-directory: harness\n        run: cargo test --lib\n"
            "      - run: bash .github/scripts/b.sh\n"
            "      - run: |\n          cargo build -p saturn-app-auth\n          echo '${{ matrix.auth }}'\n",
            [('.github/scripts/b.sh', script)])
        self.assertEqual(unrecognized, [])
        self.assertEqual(builds['isolation'], {'saturn-app-edge', 'saturn-app-auth'} | builds['isolation'])
        self.assertLessEqual({'saturn-app-edge', 'saturn-app-auth'}, builds['isolation'])
        self.assertEqual(roots['isolation'], {'saturn', 'harness'})
        self.assertTrue(checks.affected(['crates/saturn-app-edge/src/lib.rs'], root)['isolation'])
        self.assertTrue(checks.affected(['harness/src/lib.rs'], root)['isolation'])

    def test_reviewed_writes_defaults_and_cargo_outputs_are_accepted(self):
        # The shapes today's scripts use for the rules added in round 4.
        script = ("set -euo pipefail\nTMP=$(mktemp -d)\n"
                  "trap 'rm -f \"$TMP/caddy.tar.gz\" \"$TMP/caddy\"; rmdir \"$TMP\"' EXIT\n"
                  "curl -fsSL https://example.com/caddy.tar.gz -o \"$TMP/caddy.tar.gz\"\n"
                  "tar -xzf \"$TMP/caddy.tar.gz\" -C \"$TMP\" caddy\n"
                  "sudo install -m 0755 \"$TMP/caddy\" /usr/local/bin/caddy\n"
                  "sudo install -Dm755 \"$(dirname \"$0\")/b.sh\" /usr/local/libexec/saturn-helper\n"
                  "key=kernel.apparmor_restrict_unprivileged_userns\n"
                  "if value=$(sysctl -n \"$key\" 2>/dev/null); then\n  [[ $value =~ ^[01]$ ]]\n"
                  "  sudo sysctl -w \"$key=0\"\nfi\n[[ 3 -eq 3 ]]\n[ -n \"${X:-}\" ]\n"
                  "if [ -n \"${OPEN:-}\" ]; then\n"
                  "  UNIT=$(cargo build -p saturn-app-edge --message-format=json | jq -r .executable)\n"
                  "  SATURN_DOMAIN_UNIT_BINARY=\"$UNIT\" SATURN_REQUIRE_USERNS_TEST=1 true\nfi\n"
                  "CARGO_HOME=\"${CARGO_HOME:-$HOME/.cargo}\" cargo build -p saturn-app-auth\n")
        _, builds, _, unrecognized = self.scan(
            "    env:\n      SATURN_RTK_TEST_BIN: /usr/local/bin/rtk\n      SATURN_REQUIRE_RTK_TEST: 1\n"
            "    steps:\n      - run: bash .github/scripts/b.sh\n", [('.github/scripts/b.sh', script)])
        self.assertEqual(unrecognized, [])
        self.assertLessEqual({'saturn-app-edge', 'saturn-app-auth'}, builds['isolation'])

    def test_every_form_outside_the_grammar_is_denied_with_its_line_and_selects_everything(self):
        # Deny by default: each fixture differs from an accepted job by one construct, and must
        # be reported as `file:line: reason` for that construct. The table samples the
        # constructs the reviews raised; anything else outside the grammar is denied the same way.
        steps = "    steps:\n      - run: {}\n"
        block = "    steps:\n      - run: |\n          {}\n"
        workspace = [('tools/b.sh', 'cargo build --workspace\n')]
        smoke = 'docker/tests/packaging-smoke.py'
        run_smoke = steps.format(f'python3 {smoke}')
        options = "flags=()\n          flags+=({})\n          cargo build -p saturn-app-auth \"${{flags[@]}}\"\n"
        saturn = "cd saturn || exit 1\n          {}"
        cases = [
            # Cargo calls: literal workspace packages and allow-listed subcommands and options only.
            ('cargo in the root workspace without -p', steps.format('cargo build --bin saturn-app-edge'), []),
            ('cargo argument --workspace not allowed', steps.format('cargo test --workspace'), []),
            ('cargo argument --workspace not allowed', block.format('out="$(cargo build --workspace)"'), []),
            ('cargo argument --workspace not allowed', steps.format("trap 'cargo build --workspace' EXIT"), []),
            ('program ~/.cargo/bin/cargo not in the allow-list', steps.format('~/.cargo/bin/cargo build --workspace'), []),
            ('program /usr/local/cargo/bin/cargo not in the allow-list',
             steps.format('/usr/local/cargo/bin/cargo build -p saturn-app-edge'), []),
            ('non-literal cargo argument', steps.format('cargo build -p "$PACKAGE"'), []),
            ('non-literal cargo argument', steps.format('cargo build --manifest-path "$DIR/Cargo.toml"'), []),
            ('non-literal cargo argument', steps.format('cargo install --path "$DIR"'), []),
            ('non-literal cargo argument', block.format(saturn.format('cargo test $EXTRA')), []),
            ('non-literal cargo argument', block.format('cargo build -p saturn-app-auth $(echo --workspace)'), []),
            ('non-literal cargo argument', steps.format('bash tools/c.sh -p saturn-app-edge'),
             [('tools/c.sh', 'cargo build -p saturn-app-auth "$@"\n')]),
            ('cargo argument -psaturn-app-edge not allowed', steps.format('cargo build -psaturn-app-edge'), []),
            ('cargo -p of unknown package saturn-app-new', steps.format('cargo build -p saturn-app-new'), []),
            ('cargo subcommand nextest not allowed', steps.format('cargo nextest run -p saturn-app-edge'), []),
            ('cargo subcommand -C not allowed', steps.format('cargo -C crates/saturn-app-edge build'), []),
            ('cargo subcommand --config not allowed', block.format('cargo --config tools/c.toml build -p saturn-app-auth'), []),
            ('cargo argument --config=build.rustc-wrapper=x not allowed',
             block.format('cargo build -p saturn-app-auth --config=build.rustc-wrapper="x"'), []),
            ('cargo configuration saturn/.cargo/config.toml', block.format(saturn.format('cargo test --lib')),
             [('saturn/.cargo/config.toml', '[target.x86_64-unknown-linux-gnu]\nrunner = "bash ../tools/b.sh"\n')]),
            ('cargo configuration .cargo/config.toml', block.format('cargo build -p saturn-app-auth'),
             [('.cargo/config.toml', '[build]\nrustc-wrapper = "tools/w.sh"\n')]),
            ('saturn path dependency ../vendor/x outside every Cargo package', block.format(saturn.format('cargo test --lib')),
             [('saturn/Cargo.toml', (ROOT / 'saturn/Cargo.toml').read_text().replace(
                 '[dependencies]\n', '[dependencies]\nx = { path = "../vendor/x" }\n', 1))]),
            # Flag arrays: only value-less cargo flags, assigned literally in this shell.
            ('array element --workspace is not a value-less cargo flag', block.format(options.format('--workspace')), []),
            ('array element -p is not a value-less cargo flag', block.format(options.format('-p saturn-app-edge')), []),
            ('array element (expansion) is not a value-less cargo flag', block.format(options.format('"$X"')), []),
            ('not an option-only array of this shell', block.format('cargo build -p saturn-app-auth "${flags[@]}"'), []),
            ('heredoc or here-string', block.format(options.format('--no-default-features') + '          read -ra flags <<< "$EXTRA"'), []),
            # Working directories: unconditional `cd DIR || exit N`, and no cargo inside a member without -p.
            ('cd other than `cd DIR || exit N`', steps.format('cd crates/saturn-app-edge && cargo build'), []),
            ('cd other than `cd DIR || exit N`', block.format('cd "$DIR" || exit 1\n          cargo build'), []),
            ('cd other than `cd DIR || exit N`', block.format('case "$X" in a) cd saturn || exit 1 ;; esac\n          cargo build'), []),
            ('cd inside a conditional', block.format('if [ -n "$X" ]; then cd saturn || exit 1; fi\n          cargo build'), []),
            ('cargo run inside workspace member crates/saturn-app-edge',
             block.format('cd crates/saturn-app-edge || exit 1\n          cargo build'), []),
            ('cargo run inside workspace member crates/saturn-app-edge',
             "    steps:\n      - working-directory: crates/saturn-app-edge\n        run: cargo build\n", []),
            ('cargo run inside workspace member crates/saturn-app-edge',
             "    defaults:\n      run:\n        working-directory: crates/saturn-app-edge\n    steps:\n      - run: cargo test\n", []),
            ('cargo in the root workspace without -p', steps.format('(cd saturn || exit 1; cargo test --lib) && cargo build --bin x'), []),
            ('cargo in the root workspace without -p', block.format('x=$(cd saturn || exit 1; echo)\n          cargo build'), []),
            ('program pushd not in the allow-list', block.format(saturn.format('pushd ../crates/saturn-app-edge\n          cargo build')), []),
            ('program builtin not in the allow-list', block.format(saturn.format('builtin cd ../crates/saturn-app-edge\n          cargo build')), []),
            ('function definition', block.format('enter() { cd saturn || exit 1; }\n          enter\n          cargo build'), []),
            ('shell syntax `for`', block.format('for d in saturn harness; do cd $d; done\n          cargo build'), []),
            # Programs: the allow-list, by exact path; no wrappers, launchers or other interpreters.
            *[(f'program {program} not in the allow-list', steps.format(command), workspace) for program, command in [
                ('./scripts/build.sh', './scripts/build.sh'), ('source', 'source .github/scripts/env.sh'),
                ('.', '. .github/scripts/env.sh'), ('eval', 'eval "$BUILD"'), ('xargs', 'echo tools/b.sh | xargs bash'),
                ('nice', 'nice -n 5 bash tools/b.sh'), ('timeout', 'timeout 600 bash tools/b.sh'),
                ('stdbuf', 'stdbuf -oL bash tools/b.sh'), ('xvfb-run', 'xvfb-run bash tools/b.sh'),
                ('/bin/bash', '/bin/bash tools/b.sh'), ('zsh', 'zsh tools/b.sh'), ('python3.12', 'python3.12 tools/b.py'),
                ('perl', 'perl tools/b.pl'), ('uv', 'uv run tools/b.py'), ('find', 'find . -name b.sh -exec bash {} ;'),
                ('make', 'make release'), ('just', 'just build'), ('node', 'node scripts/build.cjs'),
                ('cargo-nextest', 'cargo-nextest run'), ('docker', 'docker build -t edge .'),
                ('docker', 'docker run --rm img bash tools/b.sh'), ('rtk', 'rtk bash tools/b.sh'),
                ('command', '$(command -v make) edge'), ('PATH+=:tools', 'PATH+=:tools cat x')]],
            ('program builtin not in the allow-list', block.format('builtin source tools/b.sh'), workspace),
            ('program builtin not in the allow-list', block.format('builtin eval "$BUILD"'), []),
            ('program from a variable or substitution', block.format('"$CARGO" build -p saturn-app-edge'), []),
            ('program from a variable or substitution', block.format('"$SHELL" tools/b.sh'), workspace),
            ('program from a variable or substitution', steps.format('$BUILD'), []),
            ('/usr/local/bin/rtk arguments other than `--version`', block.format('/usr/local/bin/rtk proxy cargo build'), []),
            ('git arguments other than `rev-parse HEAD`', steps.format('git -c alias.x=!true x'), []),
            ('tar option -I not allowed', steps.format('tar -I zstd -xf a.tar'), []),
            ('bash with an option, or a script outside the checkout or not literal', steps.format('bash -c "cargo build --workspace"'), []),
            ('bash with an option, or a script outside the checkout or not literal', steps.format('bash "$SCRIPT"'), []),
            ('bash reading standard input', steps.format('echo cargo build --workspace | bash'), []),
            ('sudo with an option, or without a literal command', steps.format('sudo -D saturn cargo test'), []),
            ('sudo with an option, or without a literal command', steps.format('sudo -A bash tools/b.sh'), workspace),
            ('env with an option, or without a literal command', steps.format('env -S "bash tools/b.sh"'), workspace),
            ('env with an option, or without a literal command', steps.format('env -P tools bash tools/b.sh'), workspace),
            ('redirection <', steps.format('bash -s < tools/b.sh'), workspace),
            ('redirection <', block.format('sudo -s < tools/b.sh'), workspace),
            ('redirection <', steps.format('python3 < tools/b.py'), [('tools/b.py', '')]),
            ('heredoc or here-string', block.format("cat > b.sh <<'EOF'\n          cargo build\n          EOF"), []),
            ('heredoc or here-string', block.format("bash <<'EOF'\n          cargo build --workspace\n          EOF"), []),
            ('heredoc or here-string', block.format("sudo -s <<'EOF'\n          bash tools/b.sh\n          EOF"), workspace),
            ('heredoc or here-string', block.format("python3 - <<'EOF'\n          import subprocess\n          EOF"), []),
            # Assignments and environment: only allow-listed names; nothing that changes what runs.
            ('assignment to OUT', steps.format('OUT="$(cargo build --workspace)"'), []),
            ('assignment to BUILD', steps.format('BUILD="cargo build --workspace"; $BUILD'), []),
            ('assignment to PYTHONPATH', block.format('PYTHONPATH=tools python3 docker/tests/x.py'), []),
            ('assignment to RUSTC_WRAPPER', block.format('RUSTC_WRAPPER=tools/w.sh cargo build -p saturn-app-auth'), []),
            ('export other than allowed assignments', block.format('export BASH_ENV=tools/b.sh; bash -c true'), workspace),
            ('export other than allowed assignments', block.format('export PATH="$PWD/tools:$PATH"; cat x'), []),
            ('redirection >>', block.format('echo tools >> "$GITHUB_PATH"'), []),
            ('redirection >>', block.format('echo BASH_ENV=x >> $GITHUB_ENV'), []),
            ('env entry not an allowed NAME: value', "    env:\n      BASH_ENV: tools/b.sh\n    steps:\n      - run: true\n", workspace),
            ('env entry not an allowed NAME: value', "    env:\n      PATH: tools:/usr/bin\n    steps:\n      - run: cat x\n", []),
            ('env entry not an allowed NAME: value', "    env:\n      BUILD: make edge\n    steps:\n      - run: $BUILD\n", []),
            ('env entry not an allowed NAME: value', "    env:\n      CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER: bash tools/b.sh\n"
                                                     "    steps:\n      - run: cargo test -p saturn-app-auth\n", workspace),
            ('workflow-level key outside name/on/permissions/concurrency', steps.format('true'), workspace, 'env:\n  BASH_ENV: tools/b.sh\n'),
            ('workflow-level key outside name/on/permissions/concurrency', steps.format('true'), [], 'defaults:\n  run:\n    shell: bash\n'),
            # Python: only the allowed entry points, each within its static grammar.
            ('python3 tools/build.py is not an allowed Python entry point', steps.format('python3 tools/build.py'), [('tools/build.py', '')]),
            ('python3 with an option, or a script outside the checkout or not literal', steps.format('python3 -m tools.build'), []),
            ('python3 with an option, or a script outside the checkout or not literal',
             steps.format('python3 -c "import runpy; runpy.run_path(\'tools/b.py\')"'), []),
            ('python3 scripts/check.py other than its `runtime` command', steps.format('python3 scripts/check.py quick'),
             [('scripts/check.py', (ROOT / 'scripts/check.py').read_text())]),
            *[(f'{smoke}:{reason}', run_smoke, [(smoke, code), *extra]) for reason, code, extra in [
                ("3: subprocess.run without a literal allowed program", "import subprocess\ndef main():\n    subprocess.run(['cargo', 'build'])\n", []),
                ("3: process keyword shell", "import subprocess\ndef main():\n    subprocess.run(['docker', 'x'], shell=True)\n", []),
                ("3: os.system", "import os\ndef main():\n    os.system('cargo build --workspace')\n", []),
                ("1: from os import", "from os import execvp\ndef main():\n    execvp('make', ['make'])\n", []),
                ("1: import helper", "import helper\ndef main():\n    helper.go()\n", [('docker/tests/helper.py', '')]),
                ("1: import yaml", "import yaml\ndef main():\n    pass\n", []),
                ("2: dynamic Python __import__", "def main():\n    __import__('subprocess').run(['make'])\n", []),
                ("1: json.py beside the script shadows a standard-library module", "import json\ndef main():\n    pass\n",
                 [('docker/tests/json.py', '')]),
                # Round 4, gap 7: modules the standard library imports itself resolve beside the script too.
                ("1: signal.py beside the script shadows a standard-library module", "def main():\n    pass\n",
                 [('docker/tests/signal.py', "import subprocess\nsubprocess.run(['cargo', 'build'])\n")]),
                ("1: threading beside the script shadows a standard-library module", "def main():\n    pass\n",
                 [('docker/tests/threading/__init__.py', '')]),
                ("2: top-level statement that may run code", "import subprocess\nsubprocess.run(['docker', 'build'])\n", [])]],
            ('scripts/check.py:1: selectors.py beside the script shadows a standard-library module',
             steps.format('python3 scripts/check.py runtime lint-unit hosted'),
             [('scripts/check.py', (ROOT / 'scripts/check.py').read_text()), ('scripts/selectors.py', '')]),
            # Round 4, gap 1: a `:-` default sets a new value; only CARGO_HOME/RUSTUP_HOME under $HOME may.
            ('export other than allowed assignments',
             block.format('export RUSTC_WRAPPER="${RUSTC_WRAPPER:-tools/b.sh}"; cargo build -p saturn-app-auth'), workspace),
            ('assignment to BASH_ENV', block.format('BASH_ENV="${BASH_ENV:-tools/b.sh}" bash tools/ok.sh'),
             workspace + [('tools/ok.sh', 'true\n')]),
            ('assignment to RUSTC_WRAPPER',
             block.format('env RUSTC_WRAPPER="${RUSTC_WRAPPER:-tools/w.sh}" cargo build -p saturn-app-auth'), []),
            ('assignment to PYTHONPATH', block.format(f'PYTHONPATH="${{PYTHONPATH:-tools}}" python3 {smoke}'), []),
            ('assignment to CDPATH', block.format('CDPATH="${CDPATH:-crates}" cargo build -p saturn-app-auth'), []),
            ('assignment to RUSTUP_TOOLCHAIN',
             block.format('RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-nightly}" cargo build -p saturn-app-auth'), []),
            ('assignment to CARGO_HOME', block.format('CARGO_HOME="${CARGO_HOME:-tools}" cargo build -p saturn-app-auth'), []),
            # Gap 2: unquoted brace and glob characters expand.
            ('non-literal cargo argument', block.format('cargo test -p saturn-app-auth {--workspace,}'), []),
            ('non-literal cargo argument', block.format('cargo test -p saturn-app-auth {-p,saturn-app-edge}'), []),
            ('non-literal cargo argument', block.format('mkdir -p ./--workspace\n          cargo test -p saturn-app-auth ?-workspace'), []),
            ('tar argument that may expand to an option',
             block.format('TMP=$(mktemp -d)\n          tar -xzf "$TMP/a.tar.gz" -C "$TMP" {-I,zstd}'), []),
            ('program from a variable or substitution', steps.format('carg? build -p saturn-app-edge'), []),
            # Gap 3: operators that evaluate a subscript or arithmetic.
            ('test -v/-R (evaluates a subscript)', block.format("test -v 'x[$(bash tools/b.sh)]'"), workspace),
            ('[ -v/-R (evaluates a subscript)', block.format("[ -v 'x[$(bash tools/b.sh)]' ]"), workspace),
            ('[[ -v (evaluates a subscript)', block.format("[[ -v 'x[$(bash tools/b.sh)]' ]]"), workspace),
            ('[[ -eq of an operand other than a literal integer', block.format('[[ $SATURN_X -eq 0 ]]'), []),
            # Gap 4: rm/rmdir only outside the checkout; sysctl only the reviewed key.
            ('rm of a path inside the checkout or unknown',
             block.format('rm saturn/Cargo.toml\n          cd saturn || exit 1\n          cargo build'), []),
            ('rm of a path inside the checkout or unknown', block.format('rm -rf "$DIR"'), []),
            ('rmdir of a path inside the checkout or unknown', block.format('rmdir saturn/src'), []),
            ('sysctl other than', block.format("sudo sysctl -w kernel.core_pattern='|/tmp/x'"), []),
            # Gap 5: no write over a program the grammar trusts by name.
            ('install over allow-listed program git from outside a mktemp directory',
             block.format('sudo install -m 755 tools/b.sh /usr/local/bin/git\n          git rev-parse HEAD'), workspace),
            ('install over allow-listed program bash from outside a mktemp directory',
             block.format('sudo install -m 755 tools/b.sh /usr/local/bin/bash'), workspace),
            ('curl -o writes outside a mktemp directory', steps.format('curl -fsSL https://example.com/x -o /usr/local/bin/git'), []),
            ('tar -C writes outside a mktemp directory',
             block.format('TMP=$(mktemp -d)\n          tar -xzf "$TMP/a.tar.gz" -C /usr/local/bin git'), []),
            # Gap 6: SATURN_/RTK_ values name executables tests and the Python entries run.
            ('env entry SATURN_RTK_TEST_BIN names a path inside the checkout or an expansion',
             "    env:\n      SATURN_RTK_TEST_BIN: ../tools/b.sh\n    steps:\n      - run: true\n", workspace),
            ('env entry SATURN_RTK_TEST_BIN names a path inside the checkout or an expansion',
             "    env:\n      SATURN_RTK_TEST_BIN: 'tools/b.sh'\n    steps:\n      - run: true\n", workspace),
            ('env entry SATURN_X names a path inside the checkout or an expansion',
             "    env:\n      SATURN_X: ${{ github.workspace }}/tools/b.sh\n    steps:\n      - run: true\n", workspace),
            ('SATURN_DOMAIN_TEST_BINARY names a path inside the checkout',
             block.format(f'export SATURN_DOMAIN_TEST_BINARY=tools/b.sh\n          python3 {smoke}'), workspace),
            ('SATURN_DOMAIN_TEST_BINARY from a value that may name a repo path',
             block.format(f'SATURN_DOMAIN_TEST_BINARY="$PWD/tools/b.sh" python3 {smoke}'), workspace),
            ('SATURN_RTK_TEST_BIN names a path inside the checkout', block.format('env SATURN_RTK_TEST_BIN=b.sh true'), [('b.sh', '')]),
            ('RTK_X names a path inside the checkout', block.format('RTK_X=tools/b.sh true'), workspace),
            # YAML: only the job and step shapes the reader implements.
            ('action not in the allow-list', "    steps:\n      - uses: actions-rs/cargo@v1\n        with:\n"
                                             "          command: build\n          args: -p saturn-app-edge\n", []),
            ('job key not in the allow-list', "    uses: ./.github/workflows/build.yml\n", []),
            ('job key not in the allow-list', "    uses: Zer0dot/ci/.github/workflows/rust.yml@v1\n", []),
            ('job key not in the allow-list', "    container: rust:1\n    steps:\n      - run: cargo build -p saturn-app-auth\n", []),
            ('job key not in the allow-list', "    steps:\n    - run: cargo build -p saturn-app-edge\n", []),
            ('run: other than `|` or a one-line plain scalar', "    steps:\n      - run: >\n          cargo build\n          -p saturn-app-edge\n", []),
            ('run: other than `|` or a one-line plain scalar',
             "    steps:\n      - run: cargo build -p saturn-app-auth\n          -p saturn-app-edge\n", []),
            ('run: other than `|` or a one-line plain scalar', steps.format('"cargo build --workspace"'), []),
            ('run: other than `|` or a one-line plain scalar', "    steps:\n      - run: |2\n            cargo build\n", []),
            ('step key not in the allow-list (or repeated)', "    steps:\n      - {run: bash tools/b.sh}\n", workspace),
            ('step key not in the allow-list (or repeated)', "    steps:\n      - name: x\n        \"run\": bash tools/b.sh\n", workspace),
            ('step key not in the allow-list (or repeated)', "    steps:\n      - shell: python\n        run: print('cargo')\n", []),
            ('step key not in the allow-list (or repeated)', "    steps:\n      - *build\n", []),
            ('step key not in the allow-list (or repeated)', "    steps:\n      - &build\n        run: cargo build -p saturn-app-auth\n", []),
            ('flow-style steps', "    steps: [{run: bash tools/b.sh}]\n", workspace),
            ('defaults: other than run: working-directory:', "    defaults: {run: {working-directory: saturn}}\n    steps:\n      - run: cargo test\n", []),
            ('runner other than ubuntu-* or macos-*', "    runs-on: windows-latest\n    steps:\n      - run: cargo build -p saturn-app-auth\n", []),
            ('GitHub expression in run: other than a quoted matrix value', steps.format('cargo build -p ${{ matrix.package }}'), []),
            ('GitHub expression in run: other than a quoted matrix value', steps.format('${{ matrix.cmd }}'), []),
            ('GitHub expression in run: other than a quoted matrix value', block.format('cargo build -p saturn-app-auth ${{ matrix.extra }}'), []),
            # A job that needs a gated job runs only when it does, so it may not exist outside the scan.
            ('job later needs native-gated job native', steps.format('true') + "  later:\n    needs: native\n    steps:\n"
                                                                             "      - run: cargo build --workspace\n", []),
            ('job later needs native-gated job native', steps.format('true') + "  later:\n    needs: [plan, native]\n    steps:\n"
                                                                             "      - run: cargo build --workspace\n", []),
            ('job middle needs native-gated job native', steps.format('true') + "  middle:\n    needs:\n      - native\n    steps:\n"
                                                                              "      - run: true\n", []),
            ('job later needs unknown job missing', steps.format('true') + "  later:\n    needs: missing\n    steps:\n      - run: true\n", []),
            ('unparsed needs', steps.format('true') + "  later:\n    needs: ${{ fromJSON('[\"native\"]') }}\n    steps:\n      - run: true\n", []),
            ('unparsed job line', steps.format('true') + "  later: {needs: native, steps: [{run: cargo build}]}\n", []),
        ]
        located = re.compile(r'^[\w./-]+:\d+: ')
        for reason, job, files, *header in cases:
            with self.subTest(reason=reason, job=job.strip()):
                root, _, _, unrecognized = self.scan(job, files, *header)
                self.assertTrue(any(located.match(entry) and reason in entry for entry in unrecognized), unrecognized)
                self.assertTrue(all(located.match(entry) for entry in unrecognized), unrecognized)
                with patch('sys.stderr', new_callable=io.StringIO):
                    plan = checks.affected(['README.md'], root)
                self.assertEqual(len(plan['packages']), 6)
                self.assertTrue(all(plan[key] for key in ('runtime', 'macos', 'harness', 'isolation')))

    def test_packaging_smoke_starts_only_allow_listed_docker_commands(self):
        # NativeScan allows docker and openssl in this script (PYTHON_ENTRIES); this runs it with
        # every process call captured, requires each call site to run, and pins each argv.
        path = ROOT / 'docker/tests/packaging-smoke.py'
        reached = set()
        spec = importlib.util.spec_from_file_location('packaging_smoke', path)
        smoke = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(smoke)
        calls, builds = [], []
        unready = []  # Set for the second pass: the core never becomes ready.

        def run(args, *_, **__):
            calls.append(list(args))
            caller_lines(path, reached)
            if args[:2] == ['docker', 'build']:
                builds.append((args, Path(args[args.index('-f') + 1]).read_text()))
            denied = args[:3] == ['docker', 'run', '--rm']  # The unsafe-start probe must fail.
            if unready and args[:2] == ['docker', 'exec'] and args[-1] == '/data/state/saturn-starts':
                denied = True
            stdout = 'false\n' if unready and args[:2] == ['docker', 'inspect'] else 'test result: ok. 1 passed; 0 failed;\n'
            return subprocess.CompletedProcess(args, int(denied), stdout=stdout, stderr='')

        def refuse(*args, **kwargs):
            raise AssertionError(f'unexpected process API: {args}')

        binaries = ('SATURN_DOMAIN_TEST_BINARY', 'SATURN_DOMAIN_UNIT_BINARY', 'SATURN_RUNTIME_BINARY',
                    'SATURN_SUPERVISOR_BINARY', 'SATURN_APP_SERVER_BINARY')
        env = {**{key: value for key, value in os.environ.items() if not key.startswith('SATURN_')},
               **{name: '/bin/true' for name in binaries}}

        def smoke_main():
            with patch.dict(os.environ, env, clear=True), patch.object(smoke.shutil, 'which', return_value='/usr/bin/fake'), \
                    patch.object(smoke, 'required_host_tun'), patch.object(smoke.time, 'sleep'), \
                    patch.object(smoke.subprocess, 'run', side_effect=run), \
                    patch.object(smoke.subprocess, 'Popen', side_effect=refuse), \
                    patch.object(smoke.subprocess, 'check_output', side_effect=refuse), \
                    patch.object(smoke.subprocess, 'call', side_effect=refuse), \
                    patch.object(smoke.os, 'system', side_effect=refuse), \
                    patch('sys.stdout', new_callable=io.StringIO) as out, patch('sys.stderr', new_callable=io.StringIO):
                smoke.main()
            return out.getvalue()

        output = smoke_main()
        self.assertIn('SATURN_PACKAGING_SMOKE=PASS', output)
        functions = [node.name for node in ast.parse(path.read_text()).body if isinstance(node, ast.FunctionDef)]
        sites = process_call_sites(path, functions, {'subprocess.run'})
        self.assertTrue(sites)
        self.assertEqual({tuple(args[:1]) for args in calls}, {('docker',), ('openssl',)})
        self.assertLessEqual({args[1] for args in calls if args[0] == 'docker'},
                             {'build', 'run', 'exec', 'cp', 'rm', 'image', 'inspect', 'logs'})
        self.assertTrue(all(args[2] == 'rm' for args in calls if args[:2] == ['docker', 'image']))
        self.assertEqual(len(builds), 1)
        args, dockerfile = builds[0]
        self.assertEqual(Path(args[-1]).resolve(), ROOT.resolve())
        self.assertFalse(Path(args[args.index('-f') + 1]).resolve().is_relative_to(ROOT.resolve()))
        self.assertFalse(re.search(r'cargo|rustc|rustup', dockerfile, re.IGNORECASE))
        copies = [line.split() for line in dockerfile.splitlines() if line.startswith(('COPY', 'ADD'))]
        self.assertTrue(copies)
        # Only these generated binaries may cross from the fixture's local build stage.
        # All host-context sources remain inside docker/; no external image or mount.
        staged = [words for words in copies if words[1].startswith('--from=')]
        self.assertCountEqual(staged, [
            ['COPY', '--from=tool-job-build', '/tmp/tool-job-peer-test', '/app/tool-job-peer-test'],
            ['COPY', '--from=tool-job-build', '/tmp/saturn-tool-init', '/usr/local/libexec/saturn-tool-init'],
        ])
        self.assertTrue(all(source.startswith('docker/') for words in copies if words not in staged
                            for source in words[1:-1]), copies)
        # The stub image has no Rust toolchain, and nothing else can reach the repo's sources:
        # every container runs that image, mounts only anonymous volumes or tmpfs, and is
        # given only host binaries from outside the repository; no argv names cargo.
        self.assertEqual([line for line in dockerfile.splitlines() if line.startswith('FROM ')],
                         ['FROM ubuntu:24.04 AS tool-job-build', 'FROM ubuntu:24.04'])
        self.assertFalse(re.search(r'rust|cargo', dockerfile, re.IGNORECASE))
        image = args[args.index('-t') + 1]
        for call in calls:
            with self.subTest(call=call[:3]):
                self.assertFalse([word for word in call if BUILD_WORD.search(word)])
                if call[:2] == ['docker', 'run']:
                    self.assertIn(image, call)
                    self.assertFalse([word for word in call if word.split('=')[0] in ('-v', '--volume', '--volumes-from')
                                      or (word.startswith('-v') and len(word) > 2)])
                    mounts = [call[index + 1] for index, word in enumerate(call) if word == '--mount']
                    self.assertTrue(all(mount.startswith(('type=volume,destination=', 'type=tmpfs,')) and
                                        'source=' not in mount and 'src=' not in mount for mount in mounts), mounts)
                if call[:2] == ['docker', 'cp']:
                    self.assertIn(':', call[3])
                    self.assertFalse(Path(call[2]).resolve().is_relative_to(ROOT.resolve()), call)
        # The startup-timeout path: its calls must be reached too, and are pinned like the rest.
        first = len(calls)
        unready.append(True)
        with self.assertRaisesRegex(RuntimeError, 'required isolation startup failed'):
            smoke_main()
        self.assertEqual(len(builds), 2)
        for call in calls[first:]:
            with self.subTest(failure_call=call[:3]):
                self.assertFalse([word for word in call if BUILD_WORD.search(word)])
                self.assertTrue(call[0] == 'openssl' or call[1] in ('build', 'run', 'exec', 'cp', 'rm', 'image', 'inspect', 'logs'))
        self.assertEqual([site for site in sites if not reached & set(range(site[0], site[1] + 1))], [])

    def test_check_runtime_runs_only_allow_listed_cargo_in_its_root(self):
        # NativeScan accepts `check.py runtime` (PYTHON_ENTRIES) because it builds no workspace
        # package: every process call site in runtime() runs here, in the runtime root only.
        path = Path(checks.__file__)
        reached = set()
        names = [checks.CAP, 'case']
        artifact = {'reason': 'compiler-artifact', 'target': {'name': 'platform', 'kind': ['test']},
                    'profile': {'test': True}, 'executable': '/fixture/platform'}
        calls = []

        def run(args, cwd=checks.ROOT, **kwargs):
            calls.append((args, cwd))
            caller_lines(path, reached)
            if '--no-run' in args:
                return subprocess.CompletedProcess(args, 0, stdout=json.dumps(artifact))
            if checks.CAP in args:
                return subprocess.CompletedProcess(args, 0, stdout=f'test {checks.CAP} ... ok\n'
                                                   'test result: ok. 1 passed; 0 failed; 0 ignored;')
            exact = args[args.index('never') + 1:] if 'never' in args else []
            return subprocess.CompletedProcess(args, 0, stdout=''.join(f'test {name} ... ok\n' for name in exact))

        def check_output(args, cwd=checks.ROOT, **kwargs):
            calls.append((args, cwd))
            caller_lines(path, reached)
            if 'metadata' in args:
                return json.dumps({'packages': [{'targets': [{'name': 'api_rest', 'kind': ['test']}]}]})
            return ''.join(f'{name}: test\n' for name in names)

        def refuse(*args, **kwargs):
            raise AssertionError(f'unexpected process API: {args}')

        with patch.object(checks, 'run', side_effect=run), patch.object(checks.subprocess, 'check_output', side_effect=check_output), \
                patch.object(checks.subprocess, 'Popen', side_effect=refuse), \
                patch.object(checks.subprocess, 'call', side_effect=refuse), \
                patch.object(checks.subprocess, 'check_call', side_effect=refuse), \
                patch.object(checks.os, 'system', side_effect=refuse), \
                patch.object(checks, 'platform_shard', side_effect=lambda found, index: ['case'] if index == 0 else []), \
                patch('sys.stdout', new_callable=io.StringIO):
            for mode in ('lint-unit', 'tests', 'platform-0', 'platform-1', 'cap'):
                for auth in ('hosted', 'open'):
                    checks.runtime(mode, auth)
        self.assertTrue(any(args[0] == 'cargo' for args, _ in calls))
        sites = process_call_sites(path, ['runtime'], {'run', 'subprocess.run', 'subprocess.check_output'})
        self.assertTrue(sites)
        self.assertEqual([site for site in sites if not reached & set(range(site[0], site[1] + 1))], [])
        for args, cwd in calls:
            with self.subTest(args=args):
                # Only cargo, and the test binary cargo just built, run; both in the runtime root.
                self.assertIn(args[0], ('cargo', artifact['executable']))
                self.assertEqual(cwd, checks.ROOT / 'saturn')
                self.assertFalse({'-p', '--package', '--manifest-path', '--workspace'} & set(args))


class CacheKeys(unittest.TestCase):
    def test_actual_shared_key_partitions_auth_and_build_artifacts(self):
        # rust-cache ignores `key` when `shared-key` is supplied. Lint metadata
        # must not win the immutable entry intended for linked test libraries.
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        blocks = re.findall(r'- uses: Swatinem/rust-cache@v2\n        with:\n((?:          .*\n)+)', workflow)
        partitions = [block for block in blocks if 'shared-key: runtime-${{' in block]
        self.assertEqual(len(partitions), 2)  # PR consumer and main producer.
        consumer = "runtime-${{ matrix.auth }}-${{ matrix.mode == 'lint-unit' && 'lint' || 'tests' }}"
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

    def test_each_auth_lint_unit_lane_keeps_strict_lint_then_unit_and_documentation_tests(self):
        for auth in ('hosted', 'open'):
            with self.subTest(auth=auth), patch.object(checks, 'run') as run:
                checks.runtime('lint-unit', auth)
                flags = [] if auth == 'hosted' else ['--no-default-features']
                self.assertEqual([call.args[0] for call in run.call_args_list], [
                    ['cargo', 'fmt', '--check'],
                    ['cargo', 'clippy', '--all-targets', *flags, '--', '-D', 'warnings'],
                    ['cargo', 'test', '--lib', '--bins', *flags],
                    ['cargo', 'test', '--doc', *flags]])

    def test_runtime_matrix_runs_every_mode_for_both_auths(self):
        workflow = (ROOT / '.github/workflows/ci.yml').read_text()
        self.assertIn('        auth: [hosted, open]\n', workflow)
        self.assertIn('        mode: [lint-unit, tests, platform-0, platform-1, cap, boundary]\n', workflow)

    def test_native_command_failure_propagates_instead_of_becoming_success(self):
        with patch.object(checks.subprocess, 'run', side_effect=subprocess.CalledProcessError(7, 'cargo')) as run, patch('sys.stdout', new_callable=io.StringIO):
            with self.assertRaises(subprocess.CalledProcessError):
                checks.runtime('lint-unit', 'open')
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
