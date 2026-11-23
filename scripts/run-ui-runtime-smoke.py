#!/usr/bin/env python3
"""Run the compiled client against a disposable managed production runtime."""
import argparse
import hashlib
import json
import os
import importlib.util
from pathlib import Path
import secrets
import shutil
import subprocess
import tempfile
import time
from urllib.request import urlopen
import uuid

IMAGE = 'ghcr.io/zer0dot/saturn-tenant@sha256:7b20bf9834384bcf025636ca372ddd907cc84c4fe709d711852f0c60743a430f'
SOURCE = '74f686316d5fb07a53bb4c71bc6f6bfbf3c29a1d'
ROOT = Path(__file__).resolve().parents[1]
# Aggregate browser cap only; individual check deadlines remain unchanged.
BROWSER_TIMEOUT_SECONDS = 1500
# This head's runtime needs this head's stack wiring (agent sandbox, entrypoint,
# Caddy routes); the pinned image predates it. Every profile gets it:
# (source, destination, mode). The canvas profile also adds the supervisor.
STACK_OVERLAY = (
    ('docker/entrypoint.sh', '/usr/local/bin/entrypoint.sh', 0o755),
    ('docker/agent-ns.py', '/usr/local/bin/agent-ns.py', 0o755),
    ('docker/sqlite-temp.py', '/usr/local/bin/sqlite-temp.py', 0o755),
    ('docker/tests/isolation_probe.py', '/usr/local/bin/isolation-probe.py', 0o755),
    ('docker/Caddyfile', '/app/Caddyfile', 0o644),
)


class Progress:
    def __init__(self, output, clock=time.monotonic, write=None):
        self.output, self.clock = output, clock
        self.write = write or (lambda path, value: path.write_text(json.dumps(value, indent=2) + '\n'))
        self.origin = clock()
        self.events = []
        self.active = []
        self.starts = {}

    def mark(self, phase, state, **counts):
        elapsed = self.clock() - self.origin
        if state == 'start':
            self.active.append(phase)
            self.starts[phase] = elapsed
        else:
            if phase in self.active:
                self.active.remove(phase)
            if phase in self.starts:
                counts.setdefault('duration_seconds', elapsed - self.starts.pop(phase))
        self.events.append({'phase': phase, 'state': state, 'elapsed_seconds': elapsed, **counts})
        self.write(self.output / 'launcher-progress.json', {
            'clock': 'time.monotonic relative to launcher Progress construction; not Node clock',
            'active_phase': self.active[-1] if self.active else None, 'active': self.active[:], 'elapsed_seconds': elapsed, 'events': self.events})


_spec = importlib.util.spec_from_file_location('ui_profile', Path(__file__).with_name('ui-runtime-profile.py'))
profile_policy = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(profile_policy)


def required_check_names(root, read=None):
    return profile_policy.inventory(root, read=read)[0]


def run_browser(command, *, root, env, output, progress, run=subprocess.run, read=None, required=(), manifest=None):
    read = read or (lambda path: json.loads(path.read_text()) if path.is_file() else None)
    progress.mark('browser', 'start', deadline_seconds=BROWSER_TIMEOUT_SECONDS)
    started = progress.clock()
    try:
        result = run(command, cwd=root, env=env, timeout=BROWSER_TIMEOUT_SECONDS)
        progress.mark('browser', 'end', duration_seconds=progress.clock() - started, returncode=result.returncode)
        if result.returncode == 0:
            assert manifest is not None, 'source-bound run manifest required'
            summary = profile_policy.validate_results(manifest, read(output / 'check-results.json'))
            browser = read(output / 'browser.json')
            assert isinstance(browser, dict) and browser.get('failures') == [] and browser.get('errors') == [], 'browser fault report missing or failed'
            for key in ('schema', 'source_head', 'nonce', 'profile'):
                assert type(browser.get(key)) is type(manifest[key]) and browser.get(key) == manifest[key], 'stale browser report'
            progress.write(output / 'profile-summary.json', summary)
        return result.returncode
    except BaseException as error:
        # Preserve partial observed results; absent registry names are never synthesized as checks.
        diagnostic_errors = []
        def partial(name):
            try:
                return read(output / name)
            except Exception as issue:
                diagnostic_errors.append(type(issue).__name__)
                return None
        node = partial('browser-progress.json')
        results = partial('check-results.json')
        rows = results.get('checks', []) if isinstance(results, dict) else []
        rows = rows if isinstance(rows, list) else []
        rows = [row for row in rows if isinstance(row, dict) and isinstance(row.get('name'), str) and type(row.get('passed')) is bool]
        observed = {row['name'] for row in rows}
        try:
            progress.write(output / 'browser-abort.json', {
                'reason': type(error).__name__, 'deadline_seconds': BROWSER_TIMEOUT_SECONDS,
                'duration_seconds': progress.clock() - started,
                'node_progress': node, 'partial_checks': [
                    {'name': row['name'], 'passed': row['passed']} for row in rows],
                'diagnostic_errors': diagnostic_errors,
                'not_executed': sorted(set(required) - observed),
                'required_count': len(required), 'missing_outcome': 'NOT EXECUTED', 'complete': False})
        except BaseException:
            pass  # A broken forensic sink must not replace the original process/protocol fault.
        try:
            progress.mark('browser', 'abort', duration_seconds=progress.clock() - started)
        except BaseException:
            pass

        raise


def docker(*args):
    result = subprocess.run(['docker', *map(str, args)], text=True, capture_output=True)
    if result.returncode:
        raise RuntimeError(f'Docker {args[0]} failed: {result.stderr[-3000:]}')
    return result.stdout.strip()


def cleanup_runtime(container, provider_log, output, progress, secrets_to_redact,
                    *, created, provider_started, run=subprocess.run):
    """Attempt every owned cleanup, retaining faults without masking the primary error."""
    faults = []
    def attempt(phase, action):
        try:
            progress.mark(phase, 'start')
        except BaseException as error:
            faults.append(phase + '-progress:' + type(error).__name__)
        try:
            action()
        except BaseException as error:
            faults.append(phase + ':' + type(error).__name__)
        finally:
            try:
                progress.mark(phase, 'end')
            except BaseException as error:
                faults.append(phase + '-progress:' + type(error).__name__)
    def capture(command, target, redact=False):
        result = run(command, text=True, capture_output=True)
        assert result.returncode == 0, 'cleanup command failed'
        text = result.stdout + (result.stderr if redact else '')
        if redact:
            text = text[-50000:]
            for secret in secrets_to_redact:
                text = text.replace(secret, '[synthetic credential redacted]')
        (output / target).write_text(text)
    def remove():
        result = run(['docker', 'rm', '-fv', container], capture_output=True)
        assert result.returncode == 0, 'container removal failed'
    def cleanup():
        if provider_started:
            attempt('cleanup-provider-receipt', lambda: capture(['docker','exec',container,'cat',provider_log], 'provider-requests.jsonl'))
        if created:
            attempt('cleanup-runtime-log', lambda: capture(['docker','logs',container], 'runtime.log', True))
            attempt('cleanup-container', remove)
    attempt('cleanup', cleanup)
    return faults


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--site', required=True, type=Path)
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--runtime-binary', type=Path)
    parser.add_argument('--supervisor-binary', type=Path,
                        help='canvas profile: this head\'s saturn-supervisor')
    parser.add_argument('--profile', choices=tuple(profile_policy.PROFILE_ENTRIES), default='management')
    args = parser.parse_args()
    site, output = args.site.resolve(), args.output.resolve()
    if (args.profile == 'canvas') != (args.supervisor_binary is not None):
        parser.error('--supervisor-binary is required by, and only by, the canvas profile')
    assert (site / 'index.html').is_file(), 'compiled client required'
    assert shutil.disk_usage(ROOT).free >= 8 * 1024**3, 'disposable runner needs 8 GiB free'
    output.mkdir(parents=True, exist_ok=True)
    for name in ('run-manifest.json', 'check-results.json', 'browser.json', 'identity.json', 'launcher-result.json'):
        assert not (output / name).exists(), 'fresh output directory required: ' + name
    progress = Progress(output)
    progress.mark('setup', 'start')
    head = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip()
    manifest = profile_policy.make_manifest(ROOT, args.profile, head, uuid.uuid4().hex)
    required = manifest['expected_names']
    progress.write(output / 'run-manifest.json', manifest)
    progress.write(output / 'required-check-names.json', required)
    token = secrets.token_hex(32)
    container = 'saturn-ui-regression-' + uuid.uuid4().hex[:12]
    result, primary = 1, None
    created = provider_started = False
    provider_request_log = '/tmp/ui-runtime-provider-requests.jsonl'
    secrets_to_redact = [token]
    try:
        docker('pull', IMAGE)
        image = json.loads(docker('image', 'inspect', IMAGE))[0]
        assert image['Config']['Labels']['org.opencontainers.image.version'] == '0.2.36'
        assert any(IMAGE.removeprefix('ghcr.io/') in digest for digest in image['RepoDigests'])
        env = {
            'ROLE': 'tenant',
            'SATURN_SELFHOST__MANAGED_VM': 'true',
            'SATURN_SELFHOST__OPERATOR_TOKEN': token,
            'SATURN_SESSION__SECRET': 'ui-regression-session-key-not-a-production-secret',
            'SATURN_CREDENTIALS__KEY': 'ui-regression-credential-key-not-a-production-secret',
            'SATURN_MODELS__MOCK__ADAPTER': 'openai',
            'SATURN_MODELS__MOCK__MODEL_NAME': 'mock',
            'SATURN_MODELS__MOCK__ENDPOINT': 'http://127.0.0.1:18765/v1/',
            'SATURN_MODELS__MOCK__API_KEY_ENV': 'MOCK_API_KEY',
            'MOCK_API_KEY': 'ui-regression-not-a-provider-key',
            'SATURN_TIERS__CHEAP': 'mock',
            'SATURN_TIERS__NORMAL': 'mock',
            'SATURN_TIERS__POWERFUL': 'mock',
            'SATURN_DISPATCHER__POLL_INTERVAL_MS': '50',
            'SATURN_SKILLS__SCOUT__ENABLED': 'false',
            'SATURN_TOOLS__SCOUT_INTERVAL_TURNS': '0',
        }
        secrets_to_redact.extend([env['SATURN_SESSION__SECRET'], env['SATURN_CREDENTIALS__KEY']])
        options = []
        for key, value in env.items():
            options.extend(['--env', f'{key}={value}'])
        docker('create', '--name', container, '--mount', 'type=volume,destination=/data',
               '--device', '/dev/net/tun:/dev/net/tun:rwm', '--cap-add', 'SYS_ADMIN',
               '--cap-add', 'SYS_PTRACE', '--security-opt', 'seccomp=unconfined',
               '--security-opt', 'apparmor=unconfined', '--tmpfs', '/run:mode=0755',
               '--tmpfs', '/tmp:mode=1777', '--publish', '127.0.0.1::8080', *options, IMAGE)
        created = True
        docker('cp', str(site) + '/.', container + ':/app/static/web/public/')
        docker('cp', ROOT / 'scripts/ui-runtime-provider.py', container + ':/app/ui-runtime-provider.py')
        if args.runtime_binary:
            binary = args.runtime_binary.resolve(strict=True)
            assert binary.is_file() and os.access(binary, os.X_OK)
            docker('cp', binary, container + ':/usr/local/bin/saturn')
        identity = {'profile': args.profile, 'nonce': manifest['nonce'], 'client_head': head, 'base_image': IMAGE, 'base_source': SOURCE,
                    'image_id': image['Id'], 'repo_digests': image['RepoDigests'],
                    'client_files': {str(p.relative_to(site)): hashlib.sha256(p.read_bytes()).hexdigest()
                                     for p in sorted(site.rglob('*')) if p.is_file()}}
        if args.runtime_binary:
            identity['runtime_binary_sha256'] = hashlib.sha256(binary.read_bytes()).hexdigest()
            build_receipt = json.loads((output / 'runtime-build-receipt.json').read_text())
            assert build_receipt['source_head'] == head, 'same-head runtime build receipt'
            assert build_receipt['runtime_binary_sha256'] == identity['runtime_binary_sha256'], 'same built runtime bytes'
            identity['runtime_build_receipt'] = build_receipt
        overlay = [(ROOT / source, destination, mode) for source, destination, mode in STACK_OVERLAY]
        if args.supervisor_binary:
            supervisor = args.supervisor_binary.resolve(strict=True)
            assert supervisor.is_file() and os.access(supervisor, os.X_OK)
            identity['supervisor_binary_sha256'] = hashlib.sha256(supervisor.read_bytes()).hexdigest()
            overlay.insert(0, (supervisor, '/usr/local/bin/saturn-supervisor', 0o755))
        identity['stack_overlay'] = {}
        with tempfile.TemporaryDirectory() as staging:
            for source, destination, mode in overlay:
                data = source.read_bytes()
                staged = Path(staging, Path(destination).name)
                staged.write_bytes(data)
                staged.chmod(mode)
                docker('cp', staged, container + ':' + destination)
                if destination != '/usr/local/bin/saturn-supervisor':
                    identity['stack_overlay'][destination] = hashlib.sha256(data).hexdigest()
        review_manifest = output / 'compiled-site-manifest.json'
        if review_manifest.is_file():
            exported = json.loads(review_manifest.read_text())
            assert exported['source_head'] == head, 'review artifact must use the same source head'
            assert {name: item['sha256'] for name, item in exported['files'].items()} == identity['client_files'], \
                'review archive must describe the exact delivered static files'
            receipt = json.loads((output / 'compiled-site-receipt.json').read_text())
            assert hashlib.sha256(review_manifest.read_bytes()).hexdigest() == receipt['manifest']['sha256']
            assert receipt['source_head'] == head
            archive = output / receipt['archive']['name']
            assert hashlib.sha256(archive.read_bytes()).hexdigest() == receipt['archive']['sha256'] == exported['archive']['sha256'], 'compiled archive bytes'
            identity['review_static_artifact'] = receipt
        (output / 'identity.json').write_text(json.dumps(identity, indent=2) + '\n')
        docker('start', container)
        docker('exec', container, 'touch', provider_request_log)
        docker('exec', '-d', container, '/usr/bin/python3', '/app/ui-runtime-provider.py',
               '--port', '18765', '--request-log', provider_request_log)
        provider_started = True
        bindings = json.loads(docker('inspect', '--format', '{{json .NetworkSettings.Ports}}', container))
        port = bindings['8080/tcp'][0]['HostPort']
        url = 'http://127.0.0.1:' + port
        deadline = time.monotonic() + 420
        while True:
            try:
                with urlopen(url + '/health', timeout=2) as response:
                    if response.status == 200:
                        break
            except Exception:
                pass
            state = docker('inspect', '--format', '{{.State.Running}}', container)
            if state != 'true' or time.monotonic() >= deadline:
                raise RuntimeError('managed production runtime did not become healthy')
            time.sleep(1)
        if args.runtime_binary:
            installed = docker('exec', container, 'sha256sum', '/usr/local/bin/saturn').split()[0]
            assert installed == identity['runtime_binary_sha256'], 'same-head runtime bytes'
            identity['runtime_head'] = head
            (output / 'identity.json').write_text(json.dumps(identity, indent=2) + '\n')
        if args.supervisor_binary:
            installed = docker('exec', container, 'sha256sum', '/usr/local/bin/saturn-supervisor').split()[0]
            assert installed == identity['supervisor_binary_sha256'], 'same-head supervisor bytes'
        namespace = json.loads(docker('exec', container, 'cat', '/run/saturn-agent-ns.pid'))
        assert namespace['version'] == 1 and namespace['pid'] > 1
        docker('exec', container, 'test', '-d', f'/proc/{namespace["pid"]}/ns')
        delivered = docker('exec', container, 'sha256sum', '/app/static/web/public/index.html').split()[0]
        assert delivered == identity['client_files']['index.html']
        if args.profile == 'management':
            # Health implies migrations completed; seed only the fresh managed disposable DB.
            docker('cp', ROOT / 'scripts/seed-ui-configuration-fixtures.py', container + ':/app/ui-configuration-fixtures.py')
            fixture_receipt = docker('exec', container, '/usr/bin/python3', '/app/ui-configuration-fixtures.py',
                                     '--disposable-ui-fixture', '--skills-root', '/data/skills',
                                     '--user-store', '/data/state/user.db', '/data/state/saturn.db')
            (output / 'configuration-seed.json').write_text(fixture_receipt + '\n')
        child_env = os.environ.copy()
        child_env.update({'UI_RUNTIME_URL': url, 'UI_RUNTIME_EVIDENCE': str(output),
                          'UI_RUNTIME_OPERATOR_TOKEN': token,
                          'UI_RUNTIME_PROVIDER_REQUEST_LOG': provider_request_log,
                          'UI_RUNTIME_PROVIDER_CONTAINER': container,
                          'UI_RUNTIME_MANIFEST': str(output / 'run-manifest.json')})
        progress.mark('setup', 'end')
        result = run_browser(['node', str(ROOT / 'scripts' / profile_policy.PROFILE_ENTRIES[args.profile])],
                             root=ROOT, env=child_env, output=output, progress=progress, required=required, manifest=manifest)
    except BaseException as error:
        primary = error
    finally:
        faults = cleanup_runtime(container, provider_request_log, output, progress,
                                 secrets_to_redact, created=created, provider_started=provider_started)
        try:
            progress.write(output / 'launcher-result.json', {
                'schema': 1, 'source_head': head, 'nonce': manifest['nonce'], 'profile': args.profile,
                'returncode': result, 'primary_fault': type(primary).__name__ if primary else None,
                'cleanup_faults': faults, 'complete': primary is None and result == 0 and not faults})
        except Exception:
            if primary is None:
                raise
    if primary is not None:
        raise primary
    if faults:
        raise RuntimeError('managed runtime cleanup failed: ' + ', '.join(faults))
    if result:
        raise SystemExit(result)
    print('PASS managed production runtime + compiled App lifecycle')


if __name__ == '__main__':
    main()
