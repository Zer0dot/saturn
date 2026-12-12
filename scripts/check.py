#!/usr/bin/env python3
"""Dependency-aware native CI selection and quick affected-component checks."""
import argparse
import ast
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
    ('scripts/test_update_machines.py', SELFHOST),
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
    ('scripts/migrate.sh', PLAN_ONLY),
    ('scripts/provision-tenant.sh', PLAN_ONLY),
    ('scripts/sync-tenant-env.sh', PLAN_ONLY),
)


# Runtime sources the macOS cleanup job's tests exercise; other runtime paths
# run it only on main pushes. Files with platform cfgs also select it.
MACOS_INPUTS = (
    'saturn/src/tools/protected_build/*',
    'saturn/Cargo.toml', 'saturn/Cargo.lock', 'saturn/build.rs', 'saturn/.cargo/*',
    'saturn/src/lib.rs', 'saturn/src/workspace.rs', 'saturn/src/lifecycle.rs', 'saturn/src/interrupt.rs',
    'saturn/src/config/sections.rs', 'saturn/src/tools/read_file.rs', 'saturn/src/tools/agent_fs.rs',
    'saturn/src/tools/agent_ns.rs', 'saturn/src/tools/native_exec.rs', 'saturn/src/tools/native_exec/*',
    'saturn/tests/agents/main.rs', 'saturn/tests/agents/lifecycle.rs', 'saturn/tests/common/*',
)
PLATFORM_CFG = re.compile(r'target_(?:os|vendor|family)|consts::OS')


def macos_input(path, root=ROOT):
    """Whether a runtime path can change what the macOS cleanup job compiles or tests."""
    if any(fnmatchcase(path, pattern) for pattern in MACOS_INPUTS):
        return True
    try:
        return bool(PLATFORM_CFG.search((root / path).read_text(errors='replace')))
    except OSError:
        return True  # Deleted or unreadable: it may have held a platform cfg.


def consumers(path):
    """The consumer set of a path outside the Cargo roots, or None if unknown."""
    return next((found for pattern, found in CONSUMERS if fnmatchcase(path, pattern)), None)


NATIVE = ('runtime', 'macos', 'harness', 'isolation')
JOB = re.compile(r'^  ([\w-]+):\s*(?:#.*)?$')
GATE = re.compile(r'needs\.plan\.outputs\.(\w+)')
# Any spelling of a native plan output (`outputs.runtime`, `outputs['runtime']`, ...).
# needs.plan..., in dot or index notation: the outputs object and the output named.
ACCESS = r'\s*(?:\.|\[\s*[\'"]?)\s*'
PLAN_REFERENCE = re.compile(rf'needs{ACCESS}plan\b(?:[\'"]?\]?{ACCESS}outputs\b(?:[\'"]?\]?{ACCESS}([\w-]+))?)?')
PLAN_OUTPUTS = ('packages', 'configs', *NATIVE)


class Denied(Exception):
    """A native-job input outside the allow-list grammar below."""

    def __init__(self, reason, line=None):
        super().__init__(reason)
        self.reason, self.line = reason, line


# ---------------------------------------------------------------------------
# Allow-list grammar for everything a native-gated ci.yml job runs.
#
# Deny by default: each line of a native-gated job, each command in its run
# steps, and each command in every repo script those run must match the tables
# and rules below. Anything else, including any shell or YAML syntax this reader
# does not implement, is reported as `file:line: reason`, fails the plan test
# and selects every component. Extending CI means extending these tables.
# ---------------------------------------------------------------------------

# Job and step keys a native job may use; `uses:` only these actions, with these inputs.
JOB_KEYS = frozenset({'name', 'needs', 'if', 'runs-on', 'timeout-minutes', 'strategy', 'env', 'defaults', 'steps'})
STEP_KEYS = frozenset({'name', 'if', 'uses', 'with', 'env', 'run', 'working-directory'})
ACTIONS = {
    'actions/checkout': frozenset({'ref', 'persist-credentials'}),
    'dtolnay/rust-toolchain': frozenset({'components', 'targets'}),
    'Swatinem/rust-cache': frozenset({'workspaces', 'shared-key', 'save-if'}),
}
RUNNERS = re.compile(r'(?:ubuntu|macos)-[\w.]+')  # bash is the default shell on both.

# Variables a job or script may set. Lower-case names are shell-local; an
# identity pass-through (`NAME="$NAME"`, `NAME="${NAME:-...}"`) is always allowed.
ASSIGNABLE = frozenset({'TMP', 'BINARY', 'RUNTIME', 'SUPERVISOR', 'APP_SERVER', 'UNIT', 'EXPECTED_HEAD', 'AUTH',
                        'CARGO_PROFILE_DEV_DEBUG', 'CARGO_PROFILE_TEST_DEBUG'})
ASSIGNABLE_PREFIXES = ('SATURN_', 'RTK_')  # Test inputs; neither cargo nor bash reads them.
DEFAULTED = frozenset({'RUSTUP_HOME', 'CARGO_HOME'})  # NAME="${NAME:-$HOME/...}" is allowed for these.
# Runner-provided absolute paths, never set by a native job (they are not assignable).
RUNNER_PATHS = frozenset({'HOME', 'CARGO_HOME', 'RUSTUP_HOME', 'RUNNER_TEMP'})
# Substitutions whose output cannot begin with '-'.
SAFE_SUBSTITUTIONS = frozenset({'dirname "$0"', 'mktemp -d', 'id -u', 'id -g', 'uname -m', 'uname -r'})
TEMPORARY = 'mktemp -d'  # Output: a new directory outside the checkout.

# Programs. INERT ones cannot start a program or write a file whatever their
# arguments. A tuple is a program's only accepted argument list. Otherwise a
# dict maps each accepted option to the number of values it takes; other
# arguments are data that must not be able to expand to an option, and options
# listed in `writes` (or a trailing destination for `install`) must name a path
# outside the checkout.
INERT = frozenset({'echo', 'test', '[', 'true', 'false', 'exit', 'dirname', 'uname', 'id', 'mktemp', 'grep', 'jq',
                   'sha256sum', 'sha512sum', 'chmod', 'chown', 'mkdir', 'mknod'})
# rm/rmdir: these options, and operands outside the checkout. sysctl: only the reviewed reads and write.
REMOVE_OPTIONS = {'rm': frozenset({'-f', '-r', '-R', '-rf', '-fr', '-Rf', '-fR'}), 'rmdir': frozenset()}
SYSCTL_KEY = 'kernel.apparmor_restrict_unprivileged_userns'
SYSCTL = (('-n', SYSCTL_KEY), ('-w', f'{SYSCTL_KEY}=0'))
PROGRAMS = {
    'set': ('-euo', 'pipefail'),
    'git': ('rev-parse', 'HEAD'),
    'caddy': ('version',),
    'modprobe': ('tun',),
    '/usr/local/bin/rtk': ('--version',),
    'curl': {'-fsSL': 0, '--retry': 1, '-o': 1},
    'tar': {'-xzf': 1, '-C': 1},
    'install': {'-m': 1, '-Dm755': 0},
}
WRITES = {'curl': ('-o',), 'tar': ('-C',)}  # Their destination must be inside a `mktemp -d` directory.
# Programs the grammar trusts by name: `install` may replace one only with a file from a mktemp download.
TRUSTED_NAMES = INERT | frozenset(PROGRAMS) | frozenset({'rtk', 'cargo', 'rustc', 'rustup', 'bash', 'sh', 'python3',
                                                           'sudo', 'env', 'printf', 'docker', 'openssl'})
TEST_EVALUATING = frozenset({'-v', '-R'})  # test/[/[[ operators that evaluate a subscript.
ARITHMETIC = frozenset({'-eq', '-ne', '-lt', '-le', '-gt', '-ge'})  # Operands are arithmetic in [[.
REDIRECTIONS = frozenset({'>&2', '>&1', '2>&1', '2>/dev/null', '>/dev/null'})

# What cargo calls may do. Anything else (global options, --workspace, --config,
# -C, toolchain overrides, other subcommands) is denied.
CARGO_SUBCOMMANDS = frozenset({'build', 'test', 'clippy', 'fmt', 'metadata'})
CARGO_FLAGS = frozenset({'--lib', '--bins', '--doc', '--no-run', '--all-targets', '--check', '--no-default-features',
                         '--message-format=json', '--message-format=json-render-diagnostics', '--no-deps',
                         '--format-version=1'})
CARGO_VALUES = frozenset({'-p', '--manifest-path', '--test', '--bin'})

# Python scripts native jobs may run (`python3 <script> [command ...]`). Each is
# read statically below and pinned by a behaviour test in test-ci-plan.py that
# runs it with process calls captured, requires every process call site to run,
# and checks each argv against this grammar.
PYTHON_MODULES = frozenset({'argparse', 'ast', 'fnmatch', 'hashlib', 'json', 'os', 'pathlib', 're', 'shlex', 'shutil',
                            'stat', 'subprocess', 'sys', 'tempfile', 'textwrap', 'time', 'tomllib', 'uuid'})
PYTHON_DYNAMIC = frozenset({'__import__', 'exec', 'eval', 'compile', 'getattr', 'setattr', 'delattr', 'globals',
                            'locals', 'vars', '__builtins__', 'breakpoint'})
PYTHON_PROCESS_KEYWORDS = frozenset({'shell', 'executable', 'preexec_fn', 'env'})
PYTHON_TOP_LEVEL_CALLS = frozenset({'Path', 'Path(__file__).resolve', 're.compile', 'frozenset', 'set', 'object'})
PYTHON_ENTRIES = {
    # test_packaging_smoke_starts_only_allow_listed_docker_commands
    'docker/tests/packaging-smoke.py': {
        'command': None, 'functions': None, 'programs': frozenset({'docker', 'openssl'}), 'cargo_root': None,
        'modules': {'subprocess': {'run', 'CalledProcessError', 'DEVNULL'}, 'shutil': {'which'},
                    'os': {'environ', 'access', 'X_OK', 'lstat', 'makedev', 'open', 'close', 'O_RDWR', 'O_CLOEXEC',
                           'O_NOFOLLOW'}},
    },
    # test_check_runtime_runs_only_allow_listed_cargo_in_its_root
    'scripts/check.py': {
        'command': 'runtime', 'functions': frozenset({'runtime', 'run', 'platform_shard'}), 'programs': None,
        'cargo_root': 'saturn',  # runtime() runs cargo there: read like shell cargo in that root.
        'modules': {'subprocess': {'run', 'check_output', 'PIPE', 'CalledProcessError'}, 'shutil': set(), 'os': set()},
    },
}


def path_dependencies(data):
    """Every `path` a Cargo manifest names in a dependency, patch or replace table."""
    for key, value in data.items():
        if not isinstance(value, dict):
            continue
        if key in ('dependencies', 'dev-dependencies', 'build-dependencies', 'replace'):
            entries = [value]
        elif key == 'patch':
            entries = [table for table in value.values() if isinstance(table, dict)]
        else:
            yield from path_dependencies(value)
            continue
        for table in entries:
            for entry in table.values():
                if isinstance(entry, dict) and isinstance(entry.get('path'), str):
                    yield entry['path']


def cargo_configs(root, directory):
    """Repo cargo configuration files cargo reads when run in `directory`."""
    while True:
        for name in ('config', 'config.toml'):
            if (root / directory / '.cargo' / name).is_file():
                yield os.path.normpath(os.path.join(directory, '.cargo', name))
        if directory in ('.', ''):
            return
        directory = os.path.dirname(directory) or '.'


def member_directories(members, root=ROOT):
    return {str(directory.resolve().relative_to(root.resolve())): name for name, (directory, _) in members.items()}


def cargo_call(args, cwd, members, root=ROOT):
    """What one allowed cargo call builds: ('packages', names) or ('root', a Cargo root outside the workspace)."""
    if not args or args[0] not in CARGO_SUBCOMMANDS:
        raise Denied(f'cargo subcommand {args[0] if args else "(none)"} not allowed')
    packages, manifest, index = set(), None, 1
    while index < len(args):
        word = args[index]
        index += 1
        if word == '--':
            break  # The rest goes to the test binary or clippy.
        if word in CARGO_FLAGS:
            continue
        if word in CARGO_VALUES:
            if index >= len(args):
                raise Denied(f'cargo {word} without a value')
            value, index = args[index], index + 1
            if word == '-p':
                packages.add(value)
            elif word == '--manifest-path':
                manifest = value
            continue
        if word.startswith(('-', '+')) or args[0] != 'test':
            raise Denied(f'cargo argument {word} not allowed')
    if manifest is not None and os.path.basename(manifest) != 'Cargo.toml':
        raise Denied(f'cargo --manifest-path {manifest} is not a Cargo.toml')
    directory = os.path.normpath(os.path.join(cwd, os.path.dirname(manifest) or '.') if manifest else cwd)
    if directory.startswith('..') or not (root / directory / 'Cargo.toml').is_file():
        raise Denied(f'cargo in {directory}, which has no Cargo.toml')
    for config in sorted({*cargo_configs(root, cwd), *cargo_configs(root, directory)}):
        raise Denied(f'cargo configuration {config}')
    member_dirs = member_directories(members, root)
    if directory == '.':
        if not packages:
            raise Denied('cargo in the root workspace without -p')
        if unknown := packages - members.keys():
            raise Denied(f'cargo -p of unknown package {", ".join(sorted(unknown))}')
        return 'packages', packages
    if directory in member_dirs:
        if manifest is None:
            raise Denied(f'cargo run inside workspace member {directory}; use -p or --manifest-path')
        if packages - {member_dirs[directory]}:
            raise Denied('cargo -p with a member --manifest-path')
        return 'packages', {member_dirs[directory]}
    if packages:
        raise Denied(f'cargo -p in Cargo root {directory}')
    return 'root', directory


# ---- Shell reader ----------------------------------------------------------

META = ' \t\n;&|()<>'
REDIRECTION = re.compile(r'\d*(?:&>|>>|>&|>\||<<<|<<-?|<&|<>|>|<)')
NAME = re.compile(r'[A-Za-z_]\w*')
RESERVED = frozenset({'then', 'else', 'elif', 'fi', 'do', 'done', 'esac', 'for', 'while', 'until', 'select',
                      'function', 'coproc', 'time', '}', ']]', 'in'})


def closing(text, index, opener, closer):
    """Index of the `closer` matching the `opener` at text[index], skipping quotes and substitutions."""
    depth, i = 1, index + 1
    while i < len(text):
        c = text[i]
        if c == '\\':
            i += 2
            continue
        if c == "'":
            end = text.find("'", i + 1)
            if end < 0:
                break
            i = end + 1
            continue
        if c == '"':
            i += 1
            while i < len(text) and text[i] != '"':
                if text[i] == '\\':
                    i += 1
                elif text.startswith('$(', i):
                    i = closing(text, i + 1, '(', ')')
                i += 1
            i += 1
            continue
        if text.startswith('$(', i) and opener == '{':
            i = closing(text, i + 1, '(', ')') + 1
            continue
        if c == opener:
            depth += 1
        elif c == closer:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    raise Denied(f'unterminated {opener}')


class Lexer:
    """Words (as parts), operators, redirections and newlines of the shell subset native jobs use."""

    def __init__(self, text, line):
        self.text, self.i, self.line = text, 0, line

    def tokens(self):
        tokens, text = [], self.text
        while self.i < len(text):
            c = text[self.i]
            if c in ' \t':
                self.i += 1
            elif text.startswith('\\\n', self.i):
                self.i += 2
                self.line += 1
            elif c == '\n':
                tokens.append(('nl', '\n', self.line))
                self.line += 1
                self.i += 1
            elif c == '#':
                end = text.find('\n', self.i)
                self.i = len(text) if end < 0 else end
            elif text.startswith(('&&', '||'), self.i):
                tokens.append(('op', text[self.i:self.i + 2], self.line))
                self.i += 2
            elif match := REDIRECTION.match(text, self.i):
                operator = match.group(0)
                self.i = match.end()
                if '<<' in operator:
                    raise Denied('heredoc or here-string', self.line)
                if text[self.i:self.i + 1] == '(':
                    raise Denied('process substitution', self.line)
                tokens.append(('redir', operator, self.line))
            elif c in ';|&()':
                operator = ';;' if text.startswith(';;', self.i) else c
                tokens.append(('op', operator, self.line))
                self.i += len(operator)
            else:
                line = self.line
                parts = self.word()
                if self.i < len(text) and text[self.i] == '(' and len(parts) == 1 and parts[0][0] == 'lit' and \
                        re.fullmatch(r'[A-Za-z_]\w*\+?=', parts[0][1]):
                    tokens.append(('array', self.array(parts[0][1]), line))
                else:
                    tokens.append(('word', parts, line))
        return tokens

    def array(self, head):
        """`name=(...)` or `name+=(...)`: the name, whether it appends, and each element's parts."""
        self.i += 1
        elements = []
        while True:
            while self.i < len(self.text) and self.text[self.i] in ' \t':
                self.i += 1
            if self.i >= len(self.text) or self.text[self.i] == '\n':
                raise Denied('multi-line or unterminated array', self.line)
            if self.text[self.i] == ')':
                self.i += 1
                return head.rstrip('+='), head.endswith('+='), elements
            parts = self.word()
            if not parts:
                raise Denied('array syntax', self.line)
            elements.append(parts)

    def word(self):
        parts, literal, text = [], [], self.text

        def flush():
            if literal:
                parts.append(('lit', ''.join(literal)))
                literal.clear()
        while self.i < len(text):
            c = text[self.i]
            if c in META:
                break
            if c == "'":
                end = text.find("'", self.i + 1)
                if end < 0:
                    raise Denied('unterminated quote', self.line)
                content = text[self.i + 1:end]
                flush()
                parts.append(('gh', content) if '${{' in content else ('sq', content))
                self.line += content.count('\n')
                self.i = end + 1
            elif c == '"':
                flush()
                self.i += 1
                parts.append(('dq', self.quoted(stop='"')))
            elif c == '\\':
                following = text[self.i + 1:self.i + 2]
                if following == '\n':
                    self.line += 1
                else:
                    literal.append(following)
                self.i += 2
            elif c == '$':
                flush()
                parts.append(self.dollar())
            elif c == '`':
                raise Denied('backquoted command substitution', self.line)
            else:
                literal.append(c)
                self.i += 1
        flush()
        return parts

    def quoted(self, stop):
        """Double-quoted content up to `stop` (or the end of the text when stop is None)."""
        parts, literal, text = [], [], self.text

        def flush():
            if literal:
                parts.append(('lit', ''.join(literal)))
                literal.clear()
        while True:
            if self.i >= len(text):
                if stop is None:
                    break
                raise Denied('unterminated quote', self.line)
            c = text[self.i]
            if c == stop:
                self.i += 1
                break
            if c == '\\' and text[self.i + 1:self.i + 2] in ('"', '\\', '$', '`', '\n'):
                if text[self.i + 1] == '\n':
                    self.line += 1
                else:
                    literal.append(text[self.i + 1])
                self.i += 2
            elif c == '$':
                flush()
                parts.append(self.dollar())
            elif c == '`':
                raise Denied('backquoted command substitution', self.line)
            else:
                self.line += c == '\n'
                literal.append(c)
                self.i += 1
        flush()
        return parts

    def dollar(self):
        text, i = self.text, self.i + 1
        following = text[i:i + 1]
        if following == '(':
            if text[i + 1:i + 2] == '(':
                raise Denied('arithmetic expansion', self.line)
            end = closing(text, i, '(', ')')
            code, line = text[i + 1:end], self.line
            self.line += code.count('\n')
            self.i = end + 1
            return ('sub', code, line)
        if following == '{':
            end = closing(text, i, '{', '}')
            body = text[i + 1:end]
            self.i = end + 1
            if re.fullmatch(r'[A-Za-z_]\w*|\d', body):
                return ('var', body, None)
            if match := re.fullmatch(r'([A-Za-z_]\w*|\d):-(.*)', body, re.DOTALL):
                return ('var', match.group(1), Lexer(match.group(2), self.line).quoted(stop=None))
            if match := re.fullmatch(r'([A-Za-z_]\w*)\[@\]', body):
                return ('array', match.group(1))
            raise Denied(f'parameter expansion ${{{body}}}', self.line)
        if match := NAME.match(text, i):
            self.i = match.end()
            return ('var', match.group(0), None)
        if following and following in '0123456789':
            self.i = i + 1
            return ('var', following, None)
        if following and following in '@#?$!*-':
            self.i = i + 1
            return ('special', following)
        if following in ("'", '"'):
            raise Denied('$-quoted string', self.line)
        self.i = i
        return ('lit', '$')


def flat(parts):
    """Every part of a word, looking through double quotes and `:-` defaults."""
    for part in parts:
        yield part
        if part[0] == 'dq':
            yield from flat(part[1])
        elif part[0] == 'var' and part[2] is not None:
            yield from flat(part[2])


def keyword(token):
    """The text of an unquoted literal word, as reserved words and operators of `[[` are written."""
    if token and token[0] == 'word' and len(token[1]) == 1 and token[1][0][0] == 'lit':
        return token[1][0][1]
    return None


# Unquoted characters bash brace- or glob-expands in a command word.
EXPANDING = re.compile(r'[*?\[\]{}]')


def expands(parts):
    """Whether an unquoted part of a word may be brace- or glob-expanded (a bare `[`/`]` word is not)."""
    if len(parts) == 1 and parts[0] in (('lit', '['), ('lit', ']')):
        return False
    return any(part[0] == 'lit' and EXPANDING.search(part[1]) for part in parts)


def unquoted(parts, quoted=False):
    """Literal text of parts with no expansion, or None."""
    out = []
    if not quoted and expands(parts):
        return None
    for part in parts:
        if part[0] in ('lit', 'sq'):
            out.append(part[1])
        elif part[0] == 'dq' and (inner := unquoted(part[1], quoted=True)) is not None:
            out.append(inner)
        else:
            return None
    return ''.join(out)


TEMP = object()  # The value of a `$(mktemp -d)` assignment.
CARGO_OUTPUT = object()  # The value of a `$(cargo ... | ...)` assignment: a path cargo built.


class Shell:
    """One shell: the file it reads, where it runs and what it knows about its variables."""

    def __init__(self, origin, text, first_line, cwd, args=(), here=None):
        self.origin, self.source, self.first_line = origin, text.splitlines(), first_line
        self.cwd, self.args, self.here = cwd, list(args), here
        self.values, self.arrays, self.depth = {}, {}, 0

    def subshell(self, depth=0):
        child = Shell.__new__(Shell)
        child.__dict__.update(self.__dict__)
        child.values, child.arrays, child.depth = dict(self.values), dict(self.arrays), depth
        return child

    def snippet(self, line):
        index = (line or self.first_line) - self.first_line
        return self.source[index].strip() if 0 <= index < len(self.source) else ''

    def value(self, name, default):
        """A variable's literal value, TEMP, or None when unknown (`default` is a `:-` word)."""
        if name.isdigit():
            index = int(name)
            if index == 0:
                return None
            if index > len(self.args) or self.args[index - 1] == '':
                return self.resolve(default) if default is not None else ''
            return self.args[index - 1]
        if name not in self.values:
            return None  # From the environment.
        value = self.values[name]
        return self.resolve(default) if value == '' and default is not None else value

    def resolve(self, parts, quoted=False):
        """Literal text of a word given what this shell knows, or None."""
        out = []
        if not quoted and expands(parts):
            return None
        for part in parts:
            kind = part[0]
            if kind in ('lit', 'sq'):
                out.append(part[1])
            elif kind == 'dq':
                if (inner := self.resolve(part[1], quoted=True)) is None:
                    return None
                out.append(inner)
            elif kind == 'var':
                value = self.value(part[1], part[2])
                if not isinstance(value, str):
                    return None
                out.append(value)
            else:
                return None
        return ''.join(out)

    def first(self, parts):
        """The first part a word's text starts with, looking through double quotes."""
        while parts and parts[0][0] == 'dq':
            parts = parts[0][1]
        return parts[0] if parts else None

    def lead_safe(self, parts):
        """Whether a word's text cannot begin with '-' (so it cannot become an option)."""
        text = self.resolve(parts)
        if text is not None:
            return not text.startswith('-')
        if expands(parts):
            return False
        part = self.first(parts)
        if part is None or part[0] in ('lit', 'sq'):
            return part is not None and not part[1].startswith('-')
        if part[0] == 'var':
            if part[1] in RUNNER_PATHS and part[1] not in self.values:
                return True
            value = self.value(part[1], part[2])
            return value is TEMP or isinstance(value, str) and value[:1] not in ('', '-')
        return part[0] == 'sub' and ' '.join(part[1].split()) in SAFE_SUBSTITUTIONS

    def in_temp(self, parts):
        """Whether a path is inside a `mktemp -d` directory of this shell."""
        if expands(parts) or any(part[0] == 'lit' and '..' in part[1].split('/') for part in flat(parts)):
            return False
        part = self.first(parts)
        return part is not None and (
            part[0] == 'var' and self.values.get(part[1], None) is TEMP
            or part[0] == 'sub' and ' '.join(part[1].split()) == TEMPORARY)

    def outside_checkout(self, parts):
        """Whether a write destination is a path outside the checkout."""
        text = self.resolve(parts)
        if text is not None:
            return text.startswith('/') and '..' not in text.split('/') and \
                not Path(text).resolve().is_relative_to(ROOT.resolve())
        if any(part[0] == 'lit' and '..' in part[1].split('/') for part in flat(parts)):
            return False
        part = self.first(parts)
        return part is not None and (
            part[0] == 'var' and self.values.get(part[1], None) is TEMP
            or part[0] == 'sub' and ' '.join(part[1].split()) == TEMPORARY)


def indentation(line):
    return len(line) - len(line.lstrip())


def ignorable(line):
    """A blank or comment line outside a run block."""
    return not line.strip() or line.lstrip().startswith('#')


def assignment(parts):
    """(name, value parts) of an assignment word, or None."""
    if parts and parts[0][0] == 'lit' and (match := re.match(r'([A-Za-z_]\w*)=', parts[0][1])):
        rest = parts[0][1][match.end():]
        return match.group(1), ([('lit', rest)] if rest else []) + parts[1:]
    return None


def assignable(name, value):
    if re.fullmatch(r'[a-z_][a-z0-9_]*', name) or name in ASSIGNABLE:
        return True
    if name.startswith(ASSIGNABLE_PREFIXES) and re.fullmatch(r'[A-Z0-9_]+', name):
        return True
    # NAME="$NAME" passes a variable through unchanged. A `:-` default sets a new value when NAME is
    # unset, so it is allowed only for the reviewed toolchain homes, defaulting under $HOME.
    inner = value[0][1] if len(value) == 1 and value[0][0] == 'dq' else value
    if not (len(inner) == 1 and inner[0][0] == 'var' and inner[0][1] == name):
        return False
    default = inner[0][2]
    return default is None or name in DEFAULTED and default[:1] == [('var', 'HOME', None)] and \
        all(part[0] == 'lit' and '..' not in part[1].split('/') for part in default[1:])


class Stream:
    def __init__(self, tokens):
        self.tokens, self.index = tokens, 0

    def peek(self):
        return self.tokens[self.index] if self.index < len(self.tokens) else None

    def next(self):
        token = self.peek()
        self.index += 1
        return token

    def op(self, *operators):
        token = self.peek()
        return token is not None and token[0] in ('op', 'nl') and token[1] in operators

    def word(self, *words):
        return keyword(self.peek()) in words

    def skip_newlines(self):
        while self.op('\n'):
            self.next()

    def expect(self, kind, text):
        token = self.next()
        if token is None or (keyword(token) if kind == 'word' else token[1] if token[0] == kind else None) != text:
            raise Denied(f'expected {text}', token[2] if token else None)


class NativeScan:
    """Packages and Cargo roots native jobs build, and every input outside the allow-list grammar."""

    def __init__(self, members, root):
        self.root = root
        self.members = members
        self.member_dirs = member_directories(members, root)
        self.built = {flag: set() for flag in NATIVE}
        self.roots = {flag: set() for flag in NATIVE}
        self.unrecognized = []
        self.flags = ()
        self.scripts = []  # The repo scripts being read, to refuse recursion.
        self.python_checked = {}

    def deny(self, origin, line, reason, snippet=''):
        where = f'{origin}:{line}' if line else origin
        self.unrecognized.append(f'{where}: {reason}' + (f': `{snippet}`' if snippet else ''))

    # -- Shell text --------------------------------------------------------

    def shell(self, shell, text):
        """Read one shell text (a run step or a script); report its first denial."""
        try:
            tokens = Lexer(text, shell.first_line).tokens()
            stream = Stream(tokens)
            self.sequence(stream, shell)
            if stream.peek() is not None:
                raise Denied('unexpected shell syntax', stream.peek()[2])
        except Denied as denied:
            self.deny(shell.origin, denied.line, denied.reason, shell.snippet(denied.line))

    def code(self, shell, code, line, depth):
        """Shell code nested in a word (substitution or trap), in a subshell of `shell`."""
        child = shell.subshell(depth)
        stream = Stream(Lexer(code, line).tokens())
        self.sequence(stream, child)
        if stream.peek() is not None:
            raise Denied('unexpected shell syntax', stream.peek()[2])

    def sequence(self, stream, shell, words=(), ops=()):
        while True:
            stream.skip_newlines()
            token = stream.peek()
            if token is None:
                if words or ops:
                    raise Denied(f'missing {" or ".join(words + ops)}', None)
                return
            if (token[0] == 'op' and token[1] in ops) or keyword(token) in words:
                return
            self.and_or(stream, shell)
            if stream.op(';', '\n'):
                stream.next()
            elif stream.op('&'):
                raise Denied('background command', stream.peek()[2])
            elif not (stream.peek() is None or stream.op(*ops) or stream.op(';;')):
                raise Denied('unexpected shell syntax', stream.peek()[2])

    def and_or(self, stream, shell):
        if stream.word('cd'):
            return self.cd(stream, shell)
        self.pipeline(stream, shell)
        while stream.op('&&', '||'):
            stream.next()
            stream.skip_newlines()
            shell.depth += 1
            try:
                self.pipeline(stream, shell)
            finally:
                shell.depth -= 1

    def cd(self, stream, shell):
        """`cd DIR || exit N`, unconditional within its shell: the only directory change allowed."""
        line = stream.next()[2]
        target, operator, exit_word, status = stream.next(), stream.next(), stream.next(), stream.next()
        directory = keyword(target) if target and target[0] == 'word' else None
        if directory is None and target and target[0] == 'word':
            directory = unquoted(target[1])
        if not (directory and operator and operator[:2] == ('op', '||') and keyword(exit_word) == 'exit'
                and status and keyword(status) and keyword(status).isdigit()
                and (stream.peek() is None or stream.op(';', '\n', ')'))):
            raise Denied('cd other than `cd DIR || exit N`', line)
        if shell.depth:
            raise Denied('cd inside a conditional, group, pipeline or trap', line)
        if shell.cwd is None:
            raise Denied('cd from an unknown directory', line)
        path = os.path.normpath(os.path.join(shell.cwd, directory))
        if path.startswith('..') or os.path.isabs(directory) or not (self.root / path).is_dir():
            raise Denied(f'cd to {directory}, not a checkout directory', line)
        shell.cwd = path

    def pipeline(self, stream, shell):
        if stream.word('!'):
            stream.next()
        commands = 1
        start = stream.index
        self.command(stream, shell)
        while stream.op('|'):
            stream.next()
            stream.skip_newlines()
            commands += 1
            self.command(stream, shell)
        if commands > 1:  # Elements ran in subshells: forget what their assignments recorded.
            for token in stream.tokens[start:stream.index]:
                if token[0] == 'word' and (pair := assignment(token[1])):
                    shell.values[pair[0]] = None
                elif token[0] == 'array':
                    shell.arrays[token[1][0]] = False

    def command(self, stream, shell):
        token = stream.peek()
        if token is None:
            raise Denied('missing command', None)
        if token[0] == 'op' and token[1] == '(':
            stream.next()
            self.sequence(stream, shell.subshell(), ops=(')',))
            stream.expect('op', ')')
            return self.no_redirections(stream)
        word = keyword(token)
        if word == 'if':
            return self.if_clause(stream, shell)
        if word == 'case':
            return self.case_clause(stream, shell)
        if word == '{':
            stream.next()
            shell.depth += 1
            try:
                self.sequence(stream, shell, words=('}',))
            finally:
                shell.depth -= 1
            stream.expect('word', '}')
            return self.no_redirections(stream)
        if word == '[[':
            return self.condition(stream, shell)
        if word in RESERVED:
            raise Denied(f'shell syntax `{word}`', token[2])
        self.simple(stream, shell)

    def no_redirections(self, stream):
        if stream.peek() and stream.peek()[0] in ('redir', 'word', 'array'):
            raise Denied('unexpected words after a compound command', stream.peek()[2])

    def if_clause(self, stream, shell):
        stream.next()
        shell.depth += 1
        try:
            self.sequence(stream, shell, words=('then',))
            stream.expect('word', 'then')
            self.sequence(stream, shell, words=('elif', 'else', 'fi'))
            while stream.word('elif'):
                stream.next()
                self.sequence(stream, shell, words=('then',))
                stream.expect('word', 'then')
                self.sequence(stream, shell, words=('elif', 'else', 'fi'))
            if stream.word('else'):
                stream.next()
                self.sequence(stream, shell, words=('fi',))
            stream.expect('word', 'fi')
        finally:
            shell.depth -= 1
        self.no_redirections(stream)

    def case_clause(self, stream, shell):
        line = stream.next()[2]
        subject = stream.next()
        if not subject or subject[0] != 'word':
            raise Denied('case syntax', line)
        self.data(subject[1], shell)
        stream.expect('word', 'in')
        shell.depth += 1
        try:
            while True:
                stream.skip_newlines()
                if stream.word('esac'):
                    stream.next()
                    break
                if stream.op('('):
                    stream.next()
                while True:
                    pattern = stream.next()
                    if not pattern or pattern[0] != 'word':
                        raise Denied('case pattern syntax', pattern[2] if pattern else line)
                    self.data(pattern[1], shell)
                    if stream.op('|'):
                        stream.next()
                        continue
                    stream.expect('op', ')')
                    break
                self.sequence(stream, shell, words=('esac',), ops=(';;',))
                if stream.op(';;'):
                    stream.next()
        finally:
            shell.depth -= 1
        self.no_redirections(stream)

    def condition(self, stream, shell):
        """`[[ ... ]]`: a test; only its substitutions run."""
        line = stream.next()[2]
        tokens = []
        while not stream.word(']]'):
            token = stream.next()
            if token is None or token[0] in ('nl', 'array'):
                raise Denied('[[ syntax', line)
            if token[0] == 'word':
                self.data(token[1], shell)
            tokens.append(token)
        stream.next()
        for index, token in enumerate(tokens):
            operator = keyword(token)
            if operator in TEST_EVALUATING:
                raise Denied(f'[[ {operator} (evaluates a subscript)', line)
            if operator in ARITHMETIC:
                for operand in (tokens[index - 1] if index else None, tokens[index + 1] if index + 1 < len(tokens) else None):
                    if not (operand and operand[0] == 'word' and re.fullmatch(r'-?\d+', unquoted(operand[1]) or '')):
                        raise Denied(f'[[ {operator} of an operand other than a literal integer', line)
        self.no_redirections(stream)

    def data(self, parts, shell):
        """Read the substitutions a word contains (they run)."""
        for part in parts:
            if part[0] == 'sub':
                self.code(shell, part[1], part[2], 0)
            elif part[0] == 'dq':
                self.data(part[1], shell)
            elif part[0] == 'var' and part[2] is not None:
                self.data(part[2], shell)

    def simple(self, stream, shell):
        line = stream.peek()[2]
        assignments, words = [], []
        while True:
            token = stream.peek()
            if token is None or token[0] == 'nl' or (token[0] == 'op' and token[1] != '('):
                break
            stream.next()
            if token[0] == 'op':
                raise Denied('function definition or stray (', token[2])
            if token[0] == 'redir':
                target = stream.next()
                target = unquoted(target[1]) if target and target[0] == 'word' else None
                if target is None or token[1] + target not in REDIRECTIONS:
                    raise Denied(f'redirection {token[1]}', token[2])
            elif token[0] == 'array':
                if words:
                    raise Denied('array syntax in arguments', token[2])
                self.array(token[1], shell, token[2])
            elif not words and assignment(token[1]):
                assignments.append(assignment(token[1]))
            else:
                words.append(token[1])
        for name, value in assignments:
            if not assignable(name, value):
                raise Denied(f'assignment to {name}', line)
            self.prefixed(shell, name, value, line)
            self.data(value, shell)
        if not words:
            for name, value in assignments:
                self.assign(shell, name, value)
            return
        for word in words:
            self.data(word, shell)
        self.run(words, shell, line)

    def prefixed(self, shell, name, value, line):
        """A SATURN_/RTK_ value: tests and the Python entries run paths named in them, so a value
        must not name a repo path; a path must be outside the checkout or one cargo built."""
        if not name.startswith(ASSIGNABLE_PREFIXES):
            return
        inner = value[0][1] if len(value) == 1 and value[0][0] == 'dq' else value
        if len(inner) == 1 and inner[0][0] == 'var' and inner[0][2] is None and \
                shell.values.get(inner[0][1]) is CARGO_OUTPUT:
            return
        if shell.in_temp(value):
            return
        text = shell.resolve(value)
        if text is None:
            raise Denied(f'{name} from a value that may name a repo path', line)
        if not self.inert_value(text, shell.cwd):
            raise Denied(f'{name} names a path inside the checkout', line)

    def inert_value(self, text, cwd):
        """Whether literal text names no path inside the checkout."""
        if '/' in text:
            return text.startswith('/') and '..' not in text.split('/') and not any(
                Path(text).resolve().is_relative_to(root.resolve()) for root in (ROOT, self.root))
        return not (text and ((self.root / text).exists() or cwd and (self.root / cwd / text).exists()))

    def assign(self, shell, name, value):
        if name in shell.arrays:
            shell.arrays[name] = False
        inner = value[0][1] if len(value) == 1 and value[0][0] == 'dq' else value
        if len(inner) == 1 and inner[0][0] == 'sub' and inner[0][1].split()[:1] == ['cargo']:
            # The substitution was read as cargo; its output names what cargo built. Kept even when
            # conditional: the variable then holds that output or its earlier value.
            shell.values[name] = CARGO_OUTPUT
        elif shell.depth:
            shell.values[name] = None
        elif len(value) == 1 and value[0][0] == 'sub' and ' '.join(value[0][1].split()) == TEMPORARY:
            shell.values[name] = TEMP
        else:
            shell.values[name] = shell.resolve(value)

    def array(self, array, shell, line):
        name, append, elements = array
        if not re.fullmatch(r'[a-z_][a-z0-9_]*', name):
            raise Denied(f'array assignment to {name}', line)
        for element in elements:
            if unquoted(element) not in CARGO_FLAGS:
                raise Denied(f'array element {unquoted(element) or "(expansion)"} is not a value-less cargo flag', line)
        if append and not shell.arrays.get(name):
            raise Denied(f'{name}+=(...) before {name}=(...)', line)
        if not append:
            shell.arrays[name] = True

    def run(self, words, shell, line):
        program = shell.resolve(words[0])
        if program is None:
            raise Denied('program from a variable or substitution', line)
        args = words[1:]
        if program in ('sudo', 'exec', 'env'):
            while program == 'env' and args and assignment(args[0]):
                if not assignable(*assignment(args[0])):
                    raise Denied(f'assignment to {assignment(args[0])[0]}', line)
                self.prefixed(shell, *assignment(args[0]), line)
                args = args[1:]
            if not args or (shell.resolve(args[0]) or '-').startswith('-'):
                raise Denied(f'{program} with an option, or without a literal command', line)
            return self.run(args, shell, line)
        if program != 'cargo' and any(part[0] == 'array' for word in words for part in flat(word)):
            raise Denied('array expansion outside cargo arguments', line)
        if program == 'cd':
            raise Denied('cd other than `cd DIR || exit N` starting an and-or list', line)
        if program in ('bash', 'python3'):
            return self.script(program, args, shell, line)
        if program == 'cargo':
            return self.cargo(args, shell, line)
        if program == 'trap':
            if len(args) != 2 or len(args[0]) != 1 or args[0][0][0] != 'sq' or unquoted(args[1]) != 'EXIT':
                raise Denied("trap other than `trap '<code>' EXIT`", line)
            return self.code(shell, args[0][0][1], line, 1)
        if program == 'export':
            for word in args:
                if not assignment(word) or not assignable(*assignment(word)):
                    raise Denied('export other than allowed assignments', line)
                self.prefixed(shell, *assignment(word), line)
                self.assign(shell, *assignment(word))
            return
        if program in ('test', '[') and any(shell.resolve(word) in TEST_EVALUATING for word in args):
            raise Denied(f'{program} -v/-R (evaluates a subscript)', line)
        if program in INERT:
            return
        if program in REMOVE_OPTIONS:
            for word in args:
                text = shell.resolve(word)
                if text is not None and text.startswith('-'):
                    if text not in REMOVE_OPTIONS[program]:
                        raise Denied(f'{program} option {text} not allowed', line)
                elif not shell.outside_checkout(word):
                    raise Denied(f'{program} of a path inside the checkout or unknown', line)
            return
        if program == 'sysctl':
            if tuple(shell.resolve(word) for word in args) not in SYSCTL:
                raise Denied(f'sysctl other than `-n {SYSCTL_KEY}` or `-w {SYSCTL_KEY}=0`', line)
            return
        if program == 'printf':  # Only the format could be an option (`-v` assigns a variable).
            if not args or (shell.resolve(args[0]) or '-').startswith('-'):
                raise Denied('printf without a literal format', line)
            return
        if program not in PROGRAMS:
            raise Denied(f'program {program} not in the allow-list', line)
        rule = PROGRAMS[program]
        if isinstance(rule, tuple):
            if tuple(shell.resolve(word) for word in args) != rule:
                raise Denied(f'{program} arguments other than `{" ".join(rule)}`', line)
            return
        index, positional = 0, []
        while index < len(args):
            word, index = args[index], index + 1
            text = shell.resolve(word)
            if text is not None and text.startswith('-') and text != '-':
                if text not in rule:
                    raise Denied(f'{program} option {text} not allowed', line)
                values = args[index:index + rule[text]]
                if len(values) < rule[text]:
                    raise Denied(f'{program} {text} without a value', line)
                index += rule[text]
                if text in WRITES.get(program, ()) and not all(shell.in_temp(value) for value in values):
                    raise Denied(f'{program} {text} writes outside a mktemp directory', line)
            elif not shell.lead_safe(word):
                raise Denied(f'{program} argument that may expand to an option', line)
            else:
                positional.append(word)
        if program == 'tar' and ('-C' not in [shell.resolve(word) for word in args] or
                                 any(shell.resolve(word) is None for word in positional)):
            raise Denied('tar without -C or with a non-literal member', line)
        if program == 'install' and (len(positional) < 2 or not shell.outside_checkout(positional[-1])):
            raise Denied('install into the checkout or an unknown path', line)
        if program == 'install':
            destination = shell.resolve(positional[-1])
            if destination is None:
                last = list(flat(positional[-1]))[-1]
                destination = last[1] if last[0] == 'lit' else None
            name = os.path.basename(destination) if destination else None
            if (name is None or name in TRUSTED_NAMES) and not all(shell.in_temp(word) for word in positional[:-1]):
                raise Denied(f'install over allow-listed program {name or "(unknown)"} from outside a mktemp directory', line)
        if program == 'curl' and '-o' not in [shell.resolve(word) for word in args]:
            raise Denied('curl without -o', line)

    def cargo(self, args, shell, line):
        words = []
        for word in args:
            inner = word[0][1] if len(word) == 1 and word[0][0] == 'dq' else word
            if len(inner) == 1 and inner[0][0] == 'array' and len(word) == 1 and word[0][0] == 'dq':
                if not shell.arrays.get(inner[0][1]):
                    raise Denied(f'cargo argument "${{{inner[0][1]}[@]}}" not an option-only array of this shell', line)
                continue  # Holds only value-less cargo flags.
            text = unquoted(word)
            if text is None:
                raise Denied('non-literal cargo argument', line)
            words.append(text)
        if shell.cwd is None:
            raise Denied('cargo in an unknown directory', line)
        try:
            kind, built = cargo_call(words, shell.cwd, self.members, self.root)
        except Denied as denied:
            raise Denied(denied.reason, line)
        if kind == 'packages':
            for flag in self.flags:
                self.built[flag] |= built
        else:
            self.independent(built, line, set())

    def independent(self, directory, line, seen):
        """A Cargo root outside the workspace: the root itself and every package it reaches by path."""
        if directory in seen:
            return
        seen.add(directory)
        for flag in self.flags:
            self.roots[flag].add(directory)
        manifest = tomllib.loads((self.root / directory / 'Cargo.toml').read_text())
        reached = list(path_dependencies(manifest))
        for pattern in manifest.get('workspace', {}).get('members', []):
            reached += [str(match.relative_to(self.root / directory)) for match in (self.root / directory).glob(pattern)]
        for value in reached:
            target = os.path.normpath(os.path.join(directory, value))
            if target in self.member_dirs:
                for flag in self.flags:
                    self.built[flag].add(self.member_dirs[target])
            elif not target.startswith('..') and (self.root / target / 'Cargo.toml').is_file():
                self.independent(target, line, seen)
            else:
                raise Denied(f'{directory} path dependency {value} outside every Cargo package', line)

    def script(self, program, args, shell, line):
        """`bash <repo script> [args]` or `python3 <allowed entry point> [args]`."""
        if not args:
            raise Denied(f'{program} reading standard input', line)
        path = self.script_path(args[0], shell)
        if path is None:
            raise Denied(f'{program} with an option, or a script outside the checkout or not literal', line)
        if program == 'python3':
            return self.python(path, args[1:], shell, line)
        key = (path, shell.cwd)
        if key in self.scripts:
            raise Denied(f'recursive script {path}', line)
        self.scripts.append(key)
        try:
            text = (self.root / path).read_text()
            self.shell(Shell(path, text, 1, shell.cwd, [shell.resolve(word) for word in args[1:]],
                             os.path.dirname(path)), text)
        finally:
            self.scripts.pop()

    def script_path(self, word, shell):
        """A script path relative to the checkout: literal, or "$(dirname "$0")/name" in a script."""
        inner = word[0][1] if len(word) == 1 and word[0][0] == 'dq' else word
        if len(inner) == 2 and inner[0][0] == 'sub' and ' '.join(inner[0][1].split()) == 'dirname "$0"' and \
                inner[1][0] == 'lit' and shell.here is not None:
            path = os.path.normpath(os.path.join(shell.here, inner[1][1].lstrip('/')))
        else:
            text = unquoted(word)
            if text is None or text.startswith(('-', '/', '~')) or shell.cwd is None:
                return None
            path = os.path.normpath(os.path.join(shell.cwd, text))
        return path if not path.startswith('..') and (self.root / path).is_file() else None

    def python(self, path, args, shell, line):
        entry = PYTHON_ENTRIES.get(path)
        if entry is None:
            raise Denied(f'python3 {path} is not an allowed Python entry point', line)
        if entry['command'] is not None and (not args or unquoted(args[0]) != entry['command']):
            raise Denied(f'python3 {path} other than its `{entry["command"]}` command', line)
        if path not in self.python_checked:
            self.python_checked[path] = python_problems(self.root / path, entry)
        if self.python_checked[path]:
            raise Denied(f'{path}:{self.python_checked[path][0]}', line)
        if entry['cargo_root'] is not None:
            for config in cargo_configs(self.root, entry['cargo_root']):
                raise Denied(f'cargo configuration {config}', line)
            self.independent(entry['cargo_root'], line, set())

    # -- Workflow ---------------------------------------------------------

    def workflow(self, text):
        """Read ci.yml: every job's gate, and every line of each native-gated job."""
        lines = text.split('\n')
        origin = '.github/workflows/ci.yml'
        try:
            start = lines.index('jobs:')
        except ValueError:
            return self.deny(origin, None, 'no top-level jobs:')
        for number, line in enumerate(lines[:start], 1):
            if line and not line.startswith((' ', '#')) and not re.fullmatch(
                    r'(?:name|on|permissions|concurrency):.*', line):
                self.deny(origin, number, 'workflow-level key outside name/on/permissions/concurrency', line)
        jobs, current = {}, None
        for number, line in enumerate(lines[start + 1:], start + 2):
            if not line.strip() or line.lstrip().startswith('#'):
                if current:
                    jobs[current].append((number, line))
                continue
            if match := JOB.match(line):
                current = match.group(1)
                jobs[current] = []
            elif line.startswith('    ') and current:
                jobs[current].append((number, line))
            else:
                self.deny(origin, number, 'unparsed job line', line)
        gates, needs = {}, {}
        for name, body in jobs.items():
            gate = next(((number, line) for number, line in body if line.startswith('    if:')), None)
            gates[name] = set(GATE.findall(gate[1])) & set(NATIVE) if gate else set()
            for number, line in body:
                # Gates are read from job-level `if:` lines as needs.plan.outputs.NAME, so every other
                # use of a native output, or of plan outputs as a whole, could hide one.
                for match in PLAN_REFERENCE.finditer(line):
                    output = match.group(1)
                    if output not in PLAN_OUTPUTS:
                        self.deny(origin, number, 'needs.plan used other than needs.plan.outputs.NAME', line.strip())
                    elif output in NATIVE and (gate is None or number != gate[0] or
                                               match.group(0) != f'needs.plan.outputs.{output}'):
                        self.deny(origin, number, 'native plan output outside a job-level if: '
                                                  'needs.plan.outputs.NAME', line.strip())
            needs[name] = self.needs(origin, body)
        if 'plan' in jobs:
            self.plan_outputs(origin, jobs['plan'])
        gated = {name for name, flags in gates.items() if flags}
        for name, (number, needed) in needs.items():
            for other in needed:
                if other not in jobs:
                    self.deny(origin, number, f'job {name} needs unknown job {other}')
                elif other in gated:
                    self.deny(origin, number, f'job {name} needs native-gated job {other}')
        for name in jobs:
            if gates[name]:
                self.flags = tuple(sorted(gates[name]))
                self.job(origin, name, jobs[name])
        self.flags = ()

    def needs(self, origin, body):
        for index, (number, line) in enumerate(body):
            if not line.startswith('    needs:'):
                continue
            value = line.split(':', 1)[1].split(' #')[0].strip()
            if re.fullmatch(r'[\w-]+', value):
                return number, [value]
            if re.fullmatch(r'\[ *[\w-]+(?: *, *[\w-]+)* *\]', value):
                return number, re.findall(r'[\w-]+', value)
            items = []
            for _, item in body[index + 1:]:
                if not (match := re.fullmatch(r'      - *([\w-]+) *', item)):
                    break
                items.append(match.group(1))
            if not value and items:
                return number, items
            self.deny(origin, number, 'unparsed needs', line.strip())
            return number, []
        return None, []

    def plan_outputs(self, origin, body):
        found, where = {}, body[0][0] - 1 if body else None
        for index, (number, line) in enumerate(body):
            if line == '    outputs:':
                where = number
                for number, item in body[index + 1:]:
                    if not item.startswith('      '):
                        break
                    match = re.fullmatch(r'      ([\w-]+): \$\{\{ steps\.plan\.outputs\.([\w-]+) \}\}', item)
                    if not match or match.group(1) != match.group(2):
                        self.deny(origin, number, 'plan output other than `NAME: ${{ steps.plan.outputs.NAME }}`', item)
                    else:
                        found[match.group(1)] = number
        if set(found) != set(PLAN_OUTPUTS):
            self.deny(origin, where, f'plan outputs {sorted(found)} differ from {sorted(PLAN_OUTPUTS)}')

    def job(self, origin, name, body):
        """A native-gated job: every non-comment line must match the job grammar."""
        lines = body
        values = {'cwd': '.', 'matrix': {}}
        index = 0

        def deny(number, reason, line=''):
            self.deny(origin, number, f'job {name}: {reason}', line.strip())

        def children(index, indent):
            end = index
            while end < len(lines) and (not lines[end][1].strip() or indentation(lines[end][1]) >= indent):
                end += 1
            return lines[index:end], end
        while index < len(lines):
            number, line = lines[index]
            if ignorable(line):
                index += 1
                continue
            match = re.fullmatch(r'    ([\w-]+):(?: (.*))?', line)
            if not match or match.group(1) not in JOB_KEYS:
                deny(number, 'job key not in the allow-list', line)
                index += 1
                continue
            key, value = match.group(1), (match.group(2) or '').strip()
            block, index = children(index + 1, 6)
            if key != 'steps':
                block = [item for item in block if not ignorable(item[1])]
            if key in ('name', 'if', 'timeout-minutes') and (not value or block):
                deny(number, f'{key}: is not a one-line scalar', line)
            elif key == 'needs' and (value != 'plan' or block):
                deny(number, 'needs: other than plan', line)
            elif key == 'runs-on' and (not RUNNERS.fullmatch(value) or block):
                deny(number, 'runner other than ubuntu-* or macos-*', line)
            elif key == 'strategy':
                self.strategy(value, block, values, deny)
            elif key == 'env':
                self.environment(value, block, 6, deny)
            elif key == 'defaults':
                texts = [item for _, item in block]
                directory = re.fullmatch(r'        working-directory: (.+)', texts[1]) if len(texts) == 2 else None
                if value or texts[:1] != ['      run:'] or not directory:
                    deny(number, 'defaults: other than run: working-directory:', line)
                else:
                    values['cwd'] = self.directory(directory.group(1))
                    if values['cwd'] is None:
                        deny(block[1][0], 'unknown working-directory', block[1][1])
            elif key == 'steps':
                if value:
                    deny(number, 'flow-style steps', line)
                self.steps(block, values, deny)

    def strategy(self, value, block, values, deny):
        position = 0
        block = [item for item in block if not ignorable(item[1])]
        if value:
            deny(None, 'flow-style strategy')
        while position < len(block):
            number, line = block[position]
            position += 1
            if re.fullmatch(r'      fail-fast: (?:true|false)', line):
                continue
            if line != '      matrix:':
                deny(number, 'strategy key other than fail-fast or matrix', line)
                continue
            while position < len(block) and block[position][1].startswith('        '):
                number, line = block[position]
                position += 1
                match = re.fullmatch(r'        ([\w-]+): \[([\w.-]+(?:, [\w.-]+)*)\]', line)
                if not match:
                    deny(number, 'matrix entry other than `key: [simple, values]`', line)
                else:
                    values['matrix'][match.group(1)] = match.group(2).split(', ')

    def environment(self, value, block, indent, deny):
        if value:
            deny(None, 'flow-style env')
        for number, line in block:
            match = re.fullmatch(' ' * indent + r'([A-Za-z_]\w*): (\S.*)', line)
            if not match or match.group(2)[0] in '&*!|>{[' or not assignable(match.group(1), []) or \
                    re.fullmatch(r'[a-z_][a-z0-9_]*', match.group(1)):
                deny(number, 'env entry not an allowed NAME: value', line)
            elif match.group(1).startswith(ASSIGNABLE_PREFIXES):
                text = match.group(2).split(' #')[0].strip()
                if len(text) > 1 and text[0] == text[-1] and text[0] in '\'"':
                    text = text[1:-1]
                if '$' in text or not self.inert_value(text, None):
                    deny(number, f'env entry {match.group(1)} names a path inside the checkout or an expansion', line)

    def directory(self, value):
        if re.fullmatch(r'\$\{\{ *github\.workspace *\}\}', value):
            return '.'
        path = os.path.normpath(value)
        if '$' in value or value.startswith(('/', '~', '"', "'")) or path.startswith('..') or \
                not (self.root / path).is_dir():
            return None
        return path

    def steps(self, block, values, deny):
        items, current = [], None
        for number, line in block:
            if ignorable(line) and (not line.strip() or indentation(line) <= 8):
                if current is not None and not line.strip():
                    current.append((number, line))
                continue
            if line.startswith('      - '):
                current = [(number, '        ' + line[8:])]
                items.append(current)
            elif line.startswith('        ') and current is not None:
                current.append((number, line))
            else:
                deny(number, 'unparsed step line', line)
        for item in items:
            self.step(item, values, deny)

    def step(self, item, values, deny):
        keys, index, run, cwd = {}, 0, None, values['cwd']
        while index < len(item):
            number, line = item[index]
            index += 1
            if ignorable(line):
                continue
            match = re.fullmatch(r'        ([\w-]+):(?: (.*))?', line)
            if not match or match.group(1) not in STEP_KEYS or match.group(1) in keys:
                deny(number, 'step key not in the allow-list (or repeated)', line)
                continue
            key, value = match.group(1), (match.group(2) or '').strip()
            keys[key] = value
            block = []
            while index < len(item) and (not item[index][1].strip() or
                                         len(item[index][1]) - len(item[index][1].lstrip()) > 8):
                block.append(item[index])
                index += 1
            if key == 'run':
                run = (number, value, block)
            elif key == 'with':
                action = keys.get('uses', '').split('@')[0]
                for child, entry in [item for item in block if not ignorable(item[1])]:
                    entry_match = re.fullmatch(r'          ([\w-]+): (\S.*)', entry)
                    if value or not entry_match or entry_match.group(1) not in ACTIONS.get(action, ()) or \
                            entry_match.group(2)[0] in '&*!|>{[':
                        deny(child, 'with: input not allowed for this action (uses: must come first)', entry)
            elif key == 'env':
                self.environment(value, [item for item in block if not ignorable(item[1])], 10, deny)
            elif [item for item in block if not ignorable(item[1])] or not value or value[0] in '&*!|>{[\'"':
                deny(number, f'{key}: is not a one-line plain scalar', line)
            elif key == 'uses' and value.split('@')[0] not in ACTIONS:
                deny(number, 'action not in the allow-list', line)
            elif key == 'working-directory':
                cwd = self.directory(value)
                if cwd is None:
                    deny(number, 'unknown working-directory', line)
        if ('run' in keys) == ('uses' in keys):
            deny(item[0][0], 'step without exactly one of run: or uses:', item[0][1])
        if 'with' in keys and 'uses' not in keys:
            deny(item[0][0], 'with: without uses:', item[0][1])
        if run is None or cwd is None:
            return
        number, value, block = run
        while block and not block[-1][1].strip():
            block = block[:-1]
        if value == '|':
            content = [line for _, line in block]
            indent = min((len(line) - len(line.lstrip()) for line in content if line.strip()), default=0)
            if not content or indent <= 8:
                return deny(number, 'empty or mis-indented run block')
            text = '\n'.join(line[indent:] for line in content)
            first = block[0][0]
        elif value and value[0] not in '&*!|>{[\'"%@`' and not block:
            text, first = value, number
        else:
            return deny(number, 'run: other than `|` or a one-line plain scalar', item[0][1])
        for expression in re.finditer(r"'?\$\{\{(.*?)\}\}'?", text):
            matrix = re.fullmatch(r"' *\$\{\{ *matrix\.([\w-]+) *\}\} *'", expression.group(0))
            if not matrix or matrix.group(1) not in values['matrix']:
                return deny(first + text[:expression.start()].count('\n'),
                            'GitHub expression in run: other than a quoted matrix value', expression.group(0))
        self.shell(Shell('.github/workflows/ci.yml', text, first, cwd), text)


def python_problems(path, entry):
    """Why an allowed Python entry point is outside its static grammar, as `line: reason` strings."""
    tree = ast.parse(path.read_text())
    problems = []
    functions = {node.name: node for node in tree.body if isinstance(node, ast.FunctionDef)}
    scope = list(functions) if entry['functions'] is None else sorted(entry['functions'])
    for name in scope:
        if name not in functions:
            problems.append(f'1: reviewed function {name} is missing')
    for node in tree.body:
        if isinstance(node, (ast.Import, ast.ImportFrom, ast.FunctionDef)):
            continue
        if isinstance(node, ast.Expr) and isinstance(node.value, ast.Constant):
            continue  # Docstring.
        if isinstance(node, ast.If) and ast.unparse(node) == "if __name__ == '__main__':\n    main()":
            continue
        if isinstance(node, (ast.Assign, ast.AnnAssign)) and all(
                ast.unparse(call.func) in PYTHON_TOP_LEVEL_CALLS
                for call in ast.walk(node) if isinstance(call, ast.Call)):
            continue
        if isinstance(node, ast.ClassDef) and not node.decorator_list and all(
                isinstance(item, ast.FunctionDef) and not item.decorator_list
                or isinstance(item, ast.Expr) and isinstance(item.value, ast.Constant)
                for item in node.body):
            continue
        problems.append(f'{node.lineno}: top-level statement that may run code')
    # sys.path[0] is the script's directory: a module there replaces a standard-library module of
    # that name, including one the standard library imports itself (e.g. subprocess -> signal).
    for sibling in sorted(path.parent.iterdir()):
        if sibling.name.split('.')[0] in sys.stdlib_module_names:
            problems.append(f'1: {sibling.name} beside the script shadows a standard-library module')
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            for alias in node.names:
                if alias.name not in PYTHON_MODULES or alias.asname:
                    problems.append(f'{node.lineno}: import {alias.name}')
        elif isinstance(node, ast.ImportFrom):
            if node.level or node.module not in PYTHON_MODULES or node.module in entry['modules']:
                problems.append(f'{node.lineno}: from {node.module} import')
        elif isinstance(node, ast.Name) and node.id in PYTHON_DYNAMIC:
            problems.append(f'{node.lineno}: dynamic Python {node.id}')
    nodes = [node for name in scope if name in functions for node in ast.walk(functions[name])]
    attributes = {id(node.value) for node in nodes if isinstance(node, ast.Attribute)}
    for node in nodes:
        if isinstance(node, ast.Attribute) and isinstance(node.value, ast.Name) and node.value.id in entry['modules']:
            if node.attr not in entry['modules'][node.value.id]:
                problems.append(f'{node.lineno}: {node.value.id}.{node.attr}')
        elif isinstance(node, ast.Name) and node.id in entry['modules'] and id(node) not in attributes:
            problems.append(f'{node.lineno}: {node.id} used other than as module.attribute')
        elif isinstance(node, ast.Name) and node.id in functions and node.id not in scope:
            problems.append(f'{node.lineno}: reaches {node.id} outside the reviewed functions')
        elif isinstance(node, ast.keyword) and node.arg in PYTHON_PROCESS_KEYWORDS:
            problems.append(f'{node.lineno}: process keyword {node.arg}')
        elif isinstance(node, ast.Call) and entry['programs'] is not None and \
                isinstance(node.func, ast.Attribute) and ast.unparse(node.func) == 'subprocess.run':
            argv = node.args[0] if node.args else None
            if not (isinstance(argv, ast.List) and argv.elts and isinstance(argv.elts[0], ast.Constant)
                    and argv.elts[0].value in entry['programs']):
                problems.append(f'{node.lineno}: subprocess.run without a literal allowed program')
    return sorted(set(problems), key=lambda problem: int(problem.split(':')[0]))


def native_builds(members, dependencies, root=ROOT):
    """Packages and other Cargo roots each native job builds, and every input outside the grammar.

    Packages include their path dependencies.
    """
    workflow = root / '.github/workflows/ci.yml'
    if not workflow.exists():
        return {}, {}, []
    scan = NativeScan(members, root)
    scan.workflow(workflow.read_text())
    for names in scan.built.values():
        pending = list(names)
        while pending:
            for dependency in dependencies[pending.pop()] - names:
                names.add(dependency)
                pending.append(dependency)
    return scan.built, scan.roots, scan.unrecognized


def affected(paths, root=ROOT, push=False):
    members, dependencies = workspace_graph(root)
    builds, roots, unrecognized = native_builds(members, dependencies, root)
    selected = set()
    runtime = harness = isolation = macos = False
    broad = not paths
    if unrecognized:
        # A build the scan cannot read could miss its job: fail closed.
        print('Unrecognized native build forms; selecting all components:', *unrecognized,
              sep='\n  ', file=sys.stderr)
        broad = True
    for path in paths:
        # A file inside a Cargo root a native job builds selects that job.
        rooted = {flag for flag, directories in roots.items()
                  if any(directory == '.' or path.startswith(directory + '/') for directory in directories)
                  and not (flag == 'macos' and directories == {'saturn'} and not macos_input(path, root))}
        runtime |= 'runtime' in rooted
        macos |= 'macos' in rooted
        harness |= 'harness' in rooted
        isolation |= 'isolation' in rooted
        if path.startswith('saturn/'):
            runtime = isolation = True
            macos |= macos_input(path, root)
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
    # Main pushes catch macOS-only regressions from paths PRs skip.
    macos |= push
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


def selection(base, head=None, event=None):
    push = event == 'push'
    try:
        return affected(changed_paths(base, head), push=push)
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f'Cannot narrow native checks: {error}; selecting all components.', file=sys.stderr)
        return affected([], push=push)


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
    if mode == 'lint-unit':
        run(['cargo', 'fmt', '--check'], cwd)
        run(['cargo', 'clippy', '--all-targets', *flags, '--', '-D', 'warnings'], cwd)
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
        item.add_argument('--event', help='GitHub event name; push always selects the macOS job')
    item = sub.add_parser('workspace')
    item.add_argument('config', choices=('default', 'open', 'production-hosted', 'production-open'))
    item.add_argument('--packages', required=True, help='JSON package list from the canonical plan')
    item = sub.add_parser('runtime')
    item.add_argument('mode', choices=('lint-unit', 'tests', 'platform-0', 'platform-1', 'cap'))
    item.add_argument('auth', choices=('hosted', 'open'))
    args = parser.parse_args()
    if args.command in ('plan', 'quick'):
        plan = selection(args.base, args.head, args.event)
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
