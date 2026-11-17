#!/usr/bin/env python3
"""Dependency-aware native CI selection and quick affected-component checks."""
import argparse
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


def affected(paths, root=ROOT):
    members, dependencies = workspace_graph(root)
    selected = set()
    runtime = harness = isolation = macos = False
    broad = not paths
    for path in paths:
        if path in ('AGENTS.md', 'CLAUDE.md', 'LICENSE'):
            continue
        if path.startswith('saturn/'):
            runtime = macos = isolation = True
            if path.startswith(('saturn/src/api/', 'saturn/docs/api/')) or path in ('saturn/src/events.rs', 'saturn/src/db/models.rs'):
                selected.add('saturn-app-client')
                harness = True
        elif path.startswith('harness/'):
            harness = True
        elif path in ('Cargo.toml', 'Cargo.lock'):
            selected.update(members)
        elif path.startswith('static/'):
            selected.add('saturn-app-client')
        else:
            absolute = (root / path).absolute()
            owning = {name for name, (directory, _) in members.items()
                      if absolute.is_relative_to(directory)}
            if owning:
                selected.update(owning)
                if path == 'crates/saturn-selfhost/src/tailnet.rs':
                    runtime = macos = isolation = True
                if path == RUNTIME_PINNED_FIXTURE:
                    # The runtime's compaction tests pin this client fixture.
                    runtime = True
                if 'saturn-supervisor' in owning:
                    # Proven only against real runtimes in the packaged boundary.
                    runtime = isolation = True
            else:
                broad = True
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
