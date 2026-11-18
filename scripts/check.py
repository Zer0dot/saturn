#!/usr/bin/env python3
"""Dependency-aware native CI selection and quick affected-component checks."""
import argparse
from fnmatch import fnmatchcase
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib

ROOT = Path(__file__).resolve().parents[1]
CAP = 'conversation_activity::cap_counts_one_hundred_rounds_not_parallel_calls_and_is_never_agent_speech'


def run(args, cwd=ROOT, **kwargs):
    print('+', ' '.join(map(str, args)), flush=True)
    try:
        return subprocess.run(args, cwd=cwd, check=True, **kwargs)
    except subprocess.CalledProcessError as error:
        if isinstance(error.stdout, str):
            print(error.stdout, end='', flush=True)
        raise


def workspace_graph(root=ROOT):
    manifest = tomllib.loads((root / 'Cargo.toml').read_text())
    members = {}
    for pattern in manifest['workspace']['members']:
        for directory in root.glob(pattern):
            data = tomllib.loads((directory / 'Cargo.toml').read_text())
            members[data['package']['name']] = (directory.resolve(), data)
    dependencies = {name: set() for name in members}
    by_path = {path: name for name, (path, _) in members.items()}

    def tables(data):
        for key, value in data.items():
            if key in ('dependencies', 'dev-dependencies', 'build-dependencies'):
                yield value
            elif isinstance(value, dict):
                yield from tables(value)

    for name, (directory, data) in members.items():
        for table in tables(data):
            for key, value in table.items():
                if isinstance(value, dict) and value.get('workspace'):
                    value = manifest['workspace']['dependencies'][key]
                    parent = root
                else:
                    parent = directory
                if isinstance(value, dict) and 'path' in value:
                    dependency = by_path.get((parent / value['path']).resolve())
                    if dependency:
                        dependencies[name].add(dependency)
    return members, dependencies


RUNTIME_PINNED_FIXTURE = 'crates/saturn-app-client/src/production/conversation/fixtures/compacted_history.json'

# Paths outside the three Cargo roots, mapped to the PR jobs that read or execute
# them. A consumer is a workspace package (plus its dependents), 'packages' (every
# workspace package), or a native job: 'runtime', 'macos', 'harness', 'isolation'.
# An empty set means only the always-on plan job (its contract tests) or non-PR
# workflows read the path. First match wins (`*` crosses `/`); anything unmatched
# selects everything. A new cross-root read (include_str!, a test running a repo
# script, a Docker COPY, a CI step) must be added here.
EVERYTHING = frozenset({'packages', 'runtime', 'macos', 'harness', 'isolation'})
SELFHOST = frozenset({'saturn-selfhost'})
PLAN_ONLY = frozenset()
CONSUMERS = (
    # The CI driver, the job definitions and the toolchain pin reach every job.
    ('scripts/check.py', EVERYTHING),
    ('.github/workflows/ci.yml', EVERYTHING),
    ('rust-toolchain.toml', EVERYTHING),
    # Job setup scripts.
    ('.github/scripts/install-test-caddy.sh', frozenset({'packages', 'runtime'})),
    ('.github/scripts/runtime-boundary.sh', frozenset({'runtime'})),
    ('.github/scripts/prepare-isolation-runner.sh', frozenset({'runtime', 'isolation'})),
    # Packaging: the Docker isolation and boundary probes, runtime tests and the
    # per-leg RTK install, and saturn-selfhost's script tests.
    ('docker/*', frozenset({'runtime', 'isolation', 'saturn-selfhost'})),
    ('.dockerignore', frozenset({'runtime', 'isolation'})),
    ('Caddyfile', frozenset({'runtime', 'saturn-selfhost'})),
    ('Caddyfile.prod', frozenset({'runtime', 'saturn-selfhost'})),
    ('*.md', PLAN_ONLY),
    ('selfhost/*', SELFHOST),
    ('dev.sh', SELFHOST),
    ('run.sh', SELFHOST),
    ('scripts/lib/*', SELFHOST),
    ('scripts/fly/*', SELFHOST),
    ('scripts/desloppify_i_update_machines_test.py', SELFHOST),
    # Read only by the plan job's own tests or by dispatch/scheduled/self-gated
    # workflows: never by a native job.
    ('LICENSE', PLAN_ONLY),
    ('.gitignore', PLAN_ONLY),
    ('Dockerfile', PLAN_ONLY),
    ('fly.edge.toml', PLAN_ONLY),
    ('fly.tenant.toml', PLAN_ONLY),
    ('.github/workflows/*', PLAN_ONLY),
    ('.github/scripts/candidate-source-gate.py', PLAN_ONLY),
    ('.github/scripts/ci-image-contract.py', PLAN_ONLY),
    ('.github/scripts/ci-image-contract-test.py', PLAN_ONLY),
    ('.github/scripts/ci-workflow-concurrency-test.py', PLAN_ONLY),
    ('.github/scripts/selfhost-promote.py', PLAN_ONLY),
    ('.github/scripts/test-ci-plan.py', PLAN_ONLY),
    ('.github/scripts/test-prepare-isolation-runner.py', PLAN_ONLY),
    ('.github/scripts/test-selfhost-promote.py', PLAN_ONLY),
    ('.github/scripts/test-tenant-ui-features.py', PLAN_ONLY),
    # Browser/UI tooling.
    ('scripts/ui-*', PLAN_ONLY),
    ('scripts/test-ui-*', PLAN_ONLY),
    ('scripts/test_ui_*', PLAN_ONLY),
    ('scripts/serve-ui-*', PLAN_ONLY),
    ('scripts/run-ui-runtime-smoke.py', PLAN_ONLY),
    ('scripts/export-ui-runtime-site.py', PLAN_ONLY),
    ('scripts/seed-ui-configuration-fixtures.py', PLAN_ONLY),
    ('scripts/fixtures/*', PLAN_ONLY),
    # Fleet operations, run by hand or by fly-deploy.yml.
    ('scripts/merge-legacy-identity.sh', PLAN_ONLY),
    ('scripts/migrate.sh', PLAN_ONLY),
    ('scripts/provision-tenant.sh', PLAN_ONLY),
    ('scripts/recover-tenant-dbs.sh', PLAN_ONLY),
    ('scripts/rollout-auth-hardening.sh', PLAN_ONLY),
    ('scripts/sync-tenant-env.sh', PLAN_ONLY),
)


def consumers(path):
    """The consumer set of a path outside the Cargo roots, or None if unknown."""
    return next((found for pattern, found in CONSUMERS if fnmatchcase(path, pattern)), None)


NATIVE = ('runtime', 'macos', 'harness', 'isolation')
JOB = re.compile(r'^  ([\w-]+):\s*$', re.MULTILINE)
GATE = re.compile(r"needs\.plan\.outputs\.(\w+) == 'true'")
SHELL_SCRIPT = re.compile(r'\b(?:bash|sh)\s+([\w./-]+\.sh)\b')
PACKAGE = re.compile(r'(?:^|\s)(?:-p|--package)[ =]([\w-]+)')
MANIFEST = re.compile(r'--manifest-path[ =]([\w./-]+)/Cargo\.toml')


def native_builds(members, dependencies, root=ROOT):
    """Workspace packages each native job builds, plus their path dependencies.

    Read from the `cargo -p`/`--package`/member `--manifest-path` calls in each
    ci.yml job gated on a native plan output and in the shell scripts its steps
    run (transitively), so a new build in those scripts selects its job without
    a hand list. Python helpers are not scanned: `check.py runtime` runs cargo
    only in the saturn/ root.
    """
    workflow = root / '.github/workflows/ci.yml'
    if not workflow.exists():
        return {}
    text = workflow.read_text().split('\njobs:\n', 1)[1]
    by_path = {directory: name for name, (directory, _) in members.items()}
    built = {flag: set() for flag in NATIVE}
    starts = list(JOB.finditer(text))
    for start, end in zip(starts, starts[1:] + [None]):
        job = text[start.end():end.start() if end else len(text)]
        flags = set(GATE.findall(job)) & built.keys()
        if not flags:
            continue
        sources, seen = [job], set()
        while sources:
            source = sources.pop()
            for line in source.replace('\\\n', ' ').splitlines():
                for script in SHELL_SCRIPT.findall(line):
                    if script not in seen and (root / script).is_file():
                        seen.add(script)
                        sources.append((root / script).read_text())
                if 'cargo ' not in line:
                    continue
                names = set(PACKAGE.findall(line)) & members.keys()
                names |= {by_path[path] for manifest in MANIFEST.findall(line)
                          if (path := (root / manifest).resolve()) in by_path}
                for flag in flags:
                    built[flag] |= names
    for names in built.values():
        pending = list(names)
        while pending:
            for dependency in dependencies[pending.pop()] - names:
                names.add(dependency)
                pending.append(dependency)
    return built


def affected(paths, root=ROOT):
    members, dependencies = workspace_graph(root)
    builds = native_builds(members, dependencies, root)
    selected = set()
    runtime = harness = isolation = macos = False
    broad = not paths
    for path in paths:
        if path.startswith('saturn/'):
            runtime = macos = isolation = True
            if path.startswith(('saturn/src/api/', 'saturn/docs/api/')) or path in ('saturn/src/events.rs', 'saturn/src/db/models.rs'):
                selected.add('saturn-app-client')
                harness = True
            if path == 'saturn/Cargo.toml':
                # harness/tests/genai_contract.rs pins the runtime's genai version.
                harness = True
        elif path.startswith('harness/'):
            harness = True
        elif path in ('Cargo.toml', 'Cargo.lock'):
            selected.update(members)
            # Native jobs build their workspace packages against this manifest and lock.
            runtime |= bool(builds.get('runtime'))
            macos |= bool(builds.get('macos'))
            harness |= bool(builds.get('harness'))
            isolation |= bool(builds.get('isolation'))
        elif path.startswith('static/'):
            selected.add('saturn-app-client')
        else:
            absolute = (root / path).absolute()
            owning = {name for name, (directory, _) in members.items()
                      if absolute.is_relative_to(directory)}
            if owning:
                selected.update(owning)
                # A package a native job builds (or one it depends on) selects that job.
                runtime |= bool(owning & builds.get('runtime', set()))
                macos |= bool(owning & builds.get('macos', set()))
                harness |= bool(owning & builds.get('harness', set()))
                isolation |= bool(owning & builds.get('isolation', set()))
                if path == 'crates/saturn-selfhost/src/tailnet.rs':
                    runtime = macos = isolation = True
                if path == RUNTIME_PINNED_FIXTURE:
                    # The runtime's compaction tests pin this client fixture.
                    runtime = True
                if 'saturn-supervisor' in owning:
                    # Proven only against real runtimes in the packaged boundary.
                    runtime = isolation = True
            elif (found := consumers(path)) is None:
                broad = True
            else:
                selected.update(found & members.keys())
                if 'packages' in found:
                    selected.update(members)
                runtime |= 'runtime' in found
                macos |= 'macos' in found
                harness |= 'harness' in found
                isolation |= 'isolation' in found
    if broad:
        selected.update(members)
        runtime = harness = isolation = macos = True
    while True:
        dependents = {name for name, deps in dependencies.items() if deps & selected}
        if dependents <= selected:
            break
        selected.update(dependents)
    configs = []
    if selected:
        configs.append('default')
    if selected & {'saturn-app-server', 'saturn-app-client'}:
        configs.append('open')
    if 'saturn-app-client' in selected:
        configs.extend(('production-hosted', 'production-open'))
    return {'packages': sorted(selected), 'configs': configs, 'runtime': runtime,
            'macos': macos, 'harness': harness, 'isolation': isolation}


def changed_paths(base, head=None, root=ROOT):
    # --no-renames retains both sides of renames/copies and deleted paths.
    command = ['git', 'diff', '--name-only', '--no-renames', '-z', base]
    if head:
        command.append(head)
    data = subprocess.check_output(command + ['--'], cwd=root)
    if head is None:
        data += subprocess.check_output(['git', 'ls-files', '--others', '--exclude-standard', '-z'], cwd=root)
    return [os.fsdecode(path) for path in data.split(b'\0') if path]


def selection(base, head=None):
    try:
        return affected(changed_paths(base, head))
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f'Cannot narrow native checks: {error}; selecting all components.', file=sys.stderr)
        return affected([])


def package_flags(packages):
    return [arg for name in packages for arg in ('-p', name)]


def workspace(config, packages):
    if config == 'default':
        flags = package_flags(packages)
        run(['cargo', 'clippy', *flags, '--all-targets', '--', '-D', 'warnings'])
        run(['cargo', 'test', *flags])
        if 'saturn-app-client' in packages:
            run(['cargo', 'clippy', '-p', 'saturn-app-client', '--target', 'wasm32-unknown-unknown', '--', '-D', 'warnings'])
    elif config == 'open':
        for name in ('saturn-app-server', 'saturn-app-client'):
            if name not in packages:
                continue
            flags = ['-p', name, '--no-default-features']
            if name == 'saturn-app-client':
                flags += ['--features', 'web']
            run(['cargo', 'clippy', *flags, '--all-targets', '--', '-D', 'warnings'])
            run(['cargo', 'test', *flags])
            if name == 'saturn-app-client':
                run(['cargo', 'clippy', *flags, '--target', 'wasm32-unknown-unknown', '--', '-D', 'warnings'])
    else:
        flags = ['-p', 'saturn-app-client', '--features', 'ui-gallery,ui-production']
        if config == 'production-open':
            flags = ['-p', 'saturn-app-client', '--no-default-features', '--features', 'web,ui-gallery,ui-production']
        run(['cargo', 'clippy', *flags, '--all-targets', '--', '-D', 'warnings'])
        run(['cargo', 'test', *flags])
        run(['cargo', 'clippy', *flags, '--target', 'wasm32-unknown-unknown', '--', '-D', 'warnings'])


def platform_shard(names, index):
    assert index in (0, 1), 'Unknown platform shard'
    assert names and len(names) == len(set(names)), 'Missing or duplicate platform tests'
    assert CAP in names, 'Separate cap lane no longer identifies a real platform case'
    selected = sorted(name for name in names if name != CAP
                      and hashlib.sha256(name.encode()).digest()[0] % 2 == index)
    assert selected, 'Empty platform shard'
    return selected


def runtime(mode, auth):
    cwd = ROOT / 'saturn'
    flags = [] if auth == 'hosted' else ['--no-default-features']
    if mode == 'lint':
        run(['cargo', 'fmt', '--check'], cwd)
        run(['cargo', 'clippy', '--all-targets', *flags, '--', '-D', 'warnings'], cwd)
    elif mode == 'unit':
        run(['cargo', 'test', '--lib', '--bins', *flags], cwd)
        run(['cargo', 'test', '--doc', *flags], cwd)
    elif mode == 'tests':
        metadata = json.loads(subprocess.check_output(['cargo', 'metadata', '--no-deps', '--format-version=1'], cwd=cwd))
        targets = sorted(target['name'] for package in metadata['packages'] for target in package['targets']
                         if 'test' in target['kind'] and target['name'] != 'platform')
        assert targets, 'No runtime integration targets found'
        command = ['cargo', 'test', *flags]
        for target in targets:
            command += ['--test', target]
        run(command, cwd)
    elif mode in ('platform-0', 'platform-1'):
        # Discover the real compiled test registry, including newly added cases.
        compiled = run(['cargo', 'test', '--test', 'platform', *flags, '--no-run', '--message-format=json'],
                       cwd, stdout=subprocess.PIPE, text=True)
        artifacts = [json.loads(line) for line in compiled.stdout.splitlines()]
        binaries = [item['executable'] for item in artifacts
                    if item.get('reason') == 'compiler-artifact'
                    and item['target']['name'] == 'platform' and 'test' in item['target']['kind']
                    and item['profile']['test'] and item.get('executable')]
        assert len(binaries) == 1, 'Expected exactly one compiled platform test executable'
        listing = subprocess.check_output([binaries[0], '--list', '--format', 'terse'], cwd=cwd, text=True)
        lines = listing.splitlines()
        assert lines and all(line.endswith(': test') for line in lines), 'Unexpected platform test registry'
        names = [line[:-6] for line in lines]
        index = int(mode[-1])
        selected = platform_shard(names, index)
        print(f'PLATFORM_SHARD={index}/2 discovered={len(names)} assigned={len(selected)} cap_separate=1', flush=True)
        # Cargo retains its normal package environment; exact filters prevent
        # prefix collisions. Both shards together cover every non-cap case.
        result = run(['cargo', 'test', '--test', 'platform', *flags, '--', '--exact', '--color', 'never', *selected],
                     cwd, stdout=subprocess.PIPE, text=True)
        print(result.stdout, end='', flush=True)
        executed = re.findall(r'^test (.+) \.\.\. ok$', result.stdout, re.MULTILINE)
        assert len(executed) == len(selected) and set(executed) == set(selected), 'Platform shard did not execute every assigned case'
    elif mode == 'cap':
        result = run(['cargo', 'test', '--test', 'platform', *flags, CAP, '--', '--exact'], cwd,
                     stdout=subprocess.PIPE, text=True)
        print(result.stdout, end='', flush=True)
        assert f'test {CAP} ... ok' in result.stdout
        assert 'test result: ok. 1 passed; 0 failed; 0 ignored;' in result.stdout
    else:
        raise ValueError(f'Unknown runtime mode: {mode}')


def quick(plan):
    os.environ.setdefault('CARGO_PROFILE_DEV_DEBUG', '0')
    os.environ.setdefault('CARGO_PROFILE_TEST_DEBUG', '0')
    # Deliberately a useful local preflight, not the hosted feature/security matrix.
    if plan['packages']:
        run(['cargo', 'fmt', '--all', '--check'])
        flags = package_flags(plan['packages'])
        run(['cargo', 'clippy', *flags, '--all-targets', '--', '-D', 'warnings'])
        run(['cargo', 'test', *flags])
    for component in ('runtime', 'harness'):
        if plan[component]:
            cwd = ROOT / ('saturn' if component == 'runtime' else 'harness')
            run(['cargo', 'fmt', '--check'], cwd)
            run(['cargo', 'clippy', '--lib', '--', '-D', 'warnings'], cwd)
            run(['cargo', 'test', '--lib'], cwd)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    for name in ('plan', 'quick'):
        item = sub.add_parser(name)
        item.add_argument('--base', default='origin/main')
        item.add_argument('--head')
    item = sub.add_parser('workspace')
    item.add_argument('config', choices=('default', 'open', 'production-hosted', 'production-open'))
    item.add_argument('--packages', required=True, help='JSON package list from the canonical plan')
    item = sub.add_parser('runtime')
    item.add_argument('mode', choices=('lint', 'unit', 'tests', 'platform-0', 'platform-1', 'cap'))
    item.add_argument('auth', choices=('hosted', 'open'))
    args = parser.parse_args()
    if args.command in ('plan', 'quick'):
        plan = selection(args.base, args.head)
        if args.command == 'quick':
            quick(plan)
        else:
            print(json.dumps(plan))
            if output := os.environ.get('GITHUB_OUTPUT'):
                with open(output, 'a') as stream:
                    for key, value in plan.items():
                        stream.write(f'{key}={json.dumps(value, separators=(",", ":"))}\n')
    elif args.command == 'workspace':
        packages = json.loads(args.packages)
        known, _ = workspace_graph()
        if not packages or not set(packages) <= known.keys():
            parser.error('Expected nonempty canonical workspace packages')
        workspace(args.config, packages)
    else:
        runtime(args.mode, args.auth)


if __name__ == '__main__':
    main()
