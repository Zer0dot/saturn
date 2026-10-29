#!/usr/bin/env python3
"""Run the compiled client against a disposable managed production runtime."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import shutil
import subprocess
import time
from urllib.request import urlopen
import uuid

IMAGE = 'ghcr.io/zer0dot/saturn-tenant@sha256:7b20bf9834384bcf025636ca372ddd907cc84c4fe709d711852f0c60743a430f'
SOURCE = '74f686316d5fb07a53bb4c71bc6f6bfbf3c29a1d'
ROOT = Path(__file__).resolve().parents[1]


def docker(*args):
    result = subprocess.run(['docker', *map(str, args)], text=True, capture_output=True)
    if result.returncode:
        raise RuntimeError(f'Docker {args[0]} failed: {result.stderr[-3000:]}')
    return result.stdout.strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--site', required=True, type=Path)
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--runtime-binary', type=Path)
    args = parser.parse_args()
    site, output = args.site.resolve(), args.output.resolve()
    assert (site / 'index.html').is_file(), 'compiled client required'
    assert shutil.disk_usage(ROOT).free >= 8 * 1024**3, 'disposable runner needs 8 GiB free'
    output.mkdir(parents=True, exist_ok=True)
    head = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip()
    token = secrets.token_hex(32)
    container = 'saturn-ui-regression-' + uuid.uuid4().hex[:12]
    result = 1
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
        docker('cp', str(site) + '/.', container + ':/app/static/web/public/')
        docker('cp', ROOT / 'scripts/ui-runtime-provider.py', container + ':/app/ui-runtime-provider.py')
        if args.runtime_binary:
            binary = args.runtime_binary.resolve(strict=True)
            assert binary.is_file() and os.access(binary, os.X_OK)
            docker('cp', binary, container + ':/usr/local/bin/saturn')
        identity = {'client_head': head, 'base_image': IMAGE, 'base_source': SOURCE,
                    'image_id': image['Id'], 'repo_digests': image['RepoDigests'],
                    'client_files': {str(p.relative_to(site)): hashlib.sha256(p.read_bytes()).hexdigest()
                                     for p in sorted(site.rglob('*')) if p.is_file()}}
        if args.runtime_binary:
            identity['runtime_binary_sha256'] = hashlib.sha256(binary.read_bytes()).hexdigest()
        review_manifest = output / 'compiled-site-manifest.json'
        if review_manifest.is_file():
            exported = json.loads(review_manifest.read_text())
            assert exported['source_head'] == head, 'review artifact must use the same source head'
            assert {name: item['sha256'] for name, item in exported['files'].items()} == identity['client_files'], \
                'review archive must describe the exact delivered static files'
            receipt = json.loads((output / 'compiled-site-receipt.json').read_text())
            assert hashlib.sha256(review_manifest.read_bytes()).hexdigest() == receipt['manifest']['sha256']
            identity['review_static_artifact'] = receipt
        (output / 'identity.json').write_text(json.dumps(identity, indent=2) + '\n')
        docker('start', container)
        docker('exec', container, 'touch', provider_request_log)
        docker('exec', '-d', container, '/usr/bin/python3', '/app/ui-runtime-provider.py',
               '--port', '18765', '--request-log', provider_request_log)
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
        manifest = json.loads(docker('exec', container, 'cat', '/run/saturn-agent-ns.pid'))
        assert manifest['version'] == 1 and manifest['pid'] > 1
        docker('exec', container, 'test', '-d', f'/proc/{manifest["pid"]}/ns')
        delivered = docker('exec', container, 'sha256sum', '/app/static/web/public/index.html').split()[0]
        assert delivered == identity['client_files']['index.html']
        # Health implies migrations completed; seed only the fresh managed disposable DB.
        docker('cp', ROOT / 'scripts/seed-ui-configuration-fixtures.py', container + ':/app/ui-configuration-fixtures.py')
        fixture_receipt = docker('exec', container, '/usr/bin/python3', '/app/ui-configuration-fixtures.py',
                                 '--disposable-ui-fixture', '--skills-root', '/data/skills', '/data/state/saturn.db')
        (output / 'configuration-seed.json').write_text(fixture_receipt + '\n')
        child_env = os.environ.copy()
        child_env.update({'UI_RUNTIME_URL': url, 'UI_RUNTIME_EVIDENCE': str(output),
                          'UI_RUNTIME_OPERATOR_TOKEN': token,
                          'UI_RUNTIME_PROVIDER_REQUEST_LOG': provider_request_log,
                          'UI_RUNTIME_PROVIDER_CONTAINER': container})
        result = subprocess.run(['node', str(ROOT / 'scripts/ui-production-runtime-smoke.cjs')],
                                cwd=ROOT, env=child_env, timeout=1200).returncode
    finally:
        # Only accepted synthetic fixture requests are logged; never point this runner at private state.
        captured = subprocess.run(['docker','exec',container,'cat',provider_request_log], text=True, capture_output=True)
        if captured.returncode == 0:
            (output / 'provider-requests.jsonl').write_text(captured.stdout)
        logs = subprocess.run(['docker', 'logs', container], text=True, capture_output=True)
        text = (logs.stdout + logs.stderr)[-50000:]
        for secret in secrets_to_redact:
            text = text.replace(secret, '[synthetic credential redacted]')
        (output / 'runtime.log').write_text(text)
        subprocess.run(['docker', 'rm', '-fv', container], capture_output=True)
    if result:
        raise SystemExit(result)
    print('PASS managed production runtime + compiled App lifecycle')


if __name__ == '__main__':
    main()
