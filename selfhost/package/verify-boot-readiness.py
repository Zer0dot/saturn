#!/usr/bin/env python3
"""Measure same-data restarts in an isolated Linux x86 KVM guest; no live state."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import socket
import stat
import subprocess
import tempfile
import time

REPO = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent / 'boot_readiness'
IMAGE = 'ghcr.io/zer0dot/saturn-tenant@sha256:7f24b57bf343ae0108bcc56a9d5d6f969f1a6212fe9d478a3625562ce1515106'
PHASES = ('normal', 'same-image-restart', 'pending-online', 'pending-offline', 'pending-retry', 'corrupt-cache-restart')
STAGE = re.compile(r'^\[agent-ns\] post-network readiness parent_stage=(release-pid1|await-ready|readiness-received|ready|timeout|worker-exited|readiness-rejected|failed) elapsed_secs=([0-9]+) pending_restore_requested=(0|1|UNKNOWN) timeout_secs=([0-9]+)$')


def source_fingerprint(root):
    result = {}
    def walk(path):
        meta = path.lstat()
        name = str(path.relative_to(root)) if path != root else ''
        if stat.S_ISLNK(meta.st_mode):
            value = f'link:{meta.st_mode}:{os.readlink(path)}'
        elif stat.S_ISREG(meta.st_mode):
            value = f'file:{meta.st_mode}:{hashlib.sha256(path.read_bytes()).hexdigest()}'
        else:
            value = f'node:{meta.st_mode}:{meta.st_rdev}'
        result[name] = value
        if stat.S_ISDIR(meta.st_mode):
            for child in path.iterdir():
                walk(child)
    walk(root)
    return result


def confined(root, path):
    current = root
    for part in path.relative_to(root).parts:
        current = current / part
        assert not current.is_symlink(), 'symlink in disposable staging path'
    assert root in path.resolve().parents
    return path


def stage_candidate(root):
    cache = confined(root, root / 'cache/saturn-selfhost/rootfs')
    assert cache.is_dir()
    seal = confined(root, cache.parent / 'rootfs-seal.json')
    assert seal.is_file(), 'pinned launcher must provide a verified source seal'
    assert json.loads(seal.read_text()) == source_fingerprint(cache), 'original source seal mismatch'
    runtime = confined(root, cache / 'usr/local/bin/saturn')
    before = runtime.stat()
    runtime_identity = {'sha256': hashlib.sha256(runtime.read_bytes()).hexdigest(),
                        'mtime_ns': before.st_mtime_ns, 'size': before.st_size}
    fixture = confined(root, cache / 'app/boot-readiness')
    fixture.mkdir(mode=0o755)
    for name, original in [('entrypoint.sh', 'entrypoint.sh'), ('isolation-probe.py', 'isolation-probe.py')]:
        original = confined(root, cache / 'usr/local/bin' / original)
        assert original.is_file()
        shutil.copy2(original, fixture / name)
    shutil.copyfile(HERE / 'guest_fixture.py', fixture / 'guest_fixture.py')
    (fixture / 'guest_fixture.py').chmod(0o644)
    candidate = confined(root, cache / 'usr/local/bin/agent-ns.py')
    shutil.copyfile(REPO / 'docker/agent-ns.py', candidate)
    candidate.chmod(0o755)
    target = confined(root, cache / 'usr/local/bin/entrypoint.sh')
    target.write_text('#!/bin/sh\nexec /usr/bin/python3 /app/boot-readiness/guest_fixture.py run\n')
    target.chmod(0o755)
    # The production entrypoint explicitly invokes this file with python3.
    target = confined(root, cache / 'usr/local/bin/isolation-probe.py')
    target.write_text('#!/usr/bin/python3\nimport runpy, sys\n'
                      "sys.argv = ['/app/boot-readiness/guest_fixture.py', 'probe']\n"
                      "runpy.run_path(sys.argv[0], run_name='__main__')\n")
    target.chmod(0o755)
    seal.write_text(json.dumps(source_fingerprint(cache), separators=(',', ':')))
    seal.chmod(0o600)
    assert runtime.stat().st_mtime_ns == before.st_mtime_ns and runtime.stat().st_size == before.st_size
    assert hashlib.sha256(runtime.read_bytes()).hexdigest() == runtime_identity['sha256']
    return {'runtime': runtime_identity,
            'candidate_sha256': hashlib.sha256(candidate.read_bytes()).hexdigest(),
            'fixture_sha256': hashlib.sha256((fixture / 'guest_fixture.py').read_bytes()).hexdigest(),
            'copied_probe_sha256': hashlib.sha256((fixture / 'isolation-probe.py').read_bytes()).hexdigest(),
            'source_seal_sha256': hashlib.sha256(seal.read_bytes()).hexdigest()}


def parse_log(text):
    result = {'stages': [], 'fixture': [], 'isolation_pass': False, 'base_builds': 0, 'base_rebuilds': 0, 'base_ready': 0}
    for line in text.splitlines():
        match = STAGE.fullmatch(line)
        if match:
            stage, elapsed, pending, timeout = match.groups()
            result['stages'].append({'stage': stage, 'elapsed_secs': int(elapsed),
                                     'pending_restore_requested': pending, 'timeout_secs': int(timeout)})
        elif line == '[agent-ns] building agent base rootfs (takes about a minute)':
            result['base_builds'] += 1
        elif line == '[agent-ns] agent base rootfs ready':
            result['base_ready'] += 1
        elif line == '[agent-ns] image changed -- rebuilding base':
            result['base_rebuilds'] += 1
        elif line == 'SATURN_ISOLATION_PROBE=PASS':
            result['isolation_pass'] = True
        elif line.startswith('BOOT_READINESS_FIXTURE='):
            record = json.loads(line.split('=', 1)[1])
            allowed = {'phase', 'event', 'readiness_published', 'pending_exists', 'base_stamp_sha256',
                       'runtime_sha256', 'pending_attempts', 'packages', 'active_package_processes', 'isolation_exit',
                       'image_id_sha256', 'base_exists', 'base_stamp_safe', 'upper_witness_sha256',
                       'upper_witness_survived', 'offline_fixture_valid', 'offline_source_effective', 'corrupt_cache_injected', 'corrupt_cache_repaired',
                       'isolation_probe_line', 'isolation_worker_line', 'isolation_failure_kind',
                       'isolation_subprocess_exit', 'isolation_apt_error', 'isolation_apt_metadata_kind', 'copied_probe_sha256',
                       'apt_lists_known', 'apt_lists_present', 'apt_lists_zero_size', 'apt_lists_lz4_present',
                       'apt_lists_lz4_valid', 'apt_lists_scan_complete', 'apt_lists_zero_lz4',
                       'after_apt_lists_known', 'after_apt_lists_present', 'after_apt_lists_zero_size', 'after_apt_lists_lz4_present',
                       'after_apt_lists_lz4_valid', 'after_apt_lists_scan_complete', 'after_apt_lists_zero_lz4'}
            assert set(record) <= allowed and record.get('event') in ('prepared', 'observed', 'fixture-failed')
            if 'phase' in record:
                assert record['phase'] in PHASES
            for name in ('base_stamp_sha256', 'runtime_sha256', 'image_id_sha256', 'upper_witness_sha256', 'copied_probe_sha256'):
                if record.get(name) is not None:
                    assert re.fullmatch('[0-9a-f]{64}', record[name])
            for name in ('readiness_published', 'upper_witness_survived', 'offline_fixture_valid'):
                if name in record:
                    assert record[name] is None or type(record[name]) is bool
            for name in ('pending_exists', 'base_exists', 'base_stamp_safe', 'offline_source_effective', 'corrupt_cache_injected', 'corrupt_cache_repaired',
                         'apt_lists_known', 'apt_lists_present', 'apt_lists_zero_size', 'apt_lists_lz4_present',
                         'apt_lists_lz4_valid', 'apt_lists_scan_complete', 'apt_lists_zero_lz4',
                         'after_apt_lists_known', 'after_apt_lists_present', 'after_apt_lists_zero_size', 'after_apt_lists_lz4_present',
                         'after_apt_lists_lz4_valid', 'after_apt_lists_scan_complete', 'after_apt_lists_zero_lz4'):
                if name in record:
                    assert type(record[name]) is bool
            if 'isolation_failure_kind' in record:
                assert record['isolation_failure_kind'] in ('timeout', 'subprocess-exit', 'assertion', 'other', 'none')
            if 'isolation_apt_metadata_kind' in record:
                assert record['isolation_apt_metadata_kind'] in ('hash-sum', 'lz4', 'parse', 'merge-list', 'section', 'none')
            if 'isolation_apt_error' in record:
                assert record['isolation_apt_error'] in ('permission', 'read-only', 'space', 'locking', 'signature', 'metadata', 'dns', 'network', 'other', 'none')
            for name in ('pending_attempts', 'active_package_processes', 'isolation_exit', 'isolation_subprocess_exit'):
                if record.get(name) is not None:
                    assert type(record[name]) is int and 0 <= record[name] <= 255
            for name in ('isolation_probe_line', 'isolation_worker_line'):
                if name in record:
                    assert type(record[name]) is int and 0 <= record[name] <= 10000
            if 'packages' in record:
                assert set(record['packages']) == {'sl', 'hello', 'cowsay'}
                assert all(type(value) is bool for value in record['packages'].values())
            result['fixture'].append(record)
    return result


def validate_measurements(phases, runtime_hash):
    assert len(phases) == len(PHASES)
    stamps = set()
    for phase, result in zip(PHASES, phases):
        prepared = [item for item in result['fixture'] if item.get('event') == 'prepared']
        assert len(prepared) == 1 and prepared[0]['phase'] == phase, 'missing/duplicate guest preparation'
        prepared = prepared[0]
        observed = [item for item in result['fixture'] if item.get('event') == 'observed']
        assert len(observed) == 1 and observed[0]['phase'] == phase, 'missing/duplicate guest observation'
        observed = observed[0]
        assert observed['runtime_sha256'] == runtime_hash, 'runtime identity changed'
        stamps.add(observed['base_stamp_sha256'])
        if phase != 'normal':
            assert result['base_builds'] == 0 and result['base_rebuilds'] == 0 and result['base_ready'] == 0, 'same-image restart rebuilt the agent base'
            assert prepared['base_exists'] and prepared['base_stamp_safe'], 'unsafe/missing persisted base completion'
            assert prepared['base_stamp_sha256'] == prepared['image_id_sha256'], 'persisted base completion identity mismatch'
            assert observed['upper_witness_survived'], 'startup discarded the prior upper layer'
        assert any(stage['stage'] == 'release-pid1' for stage in result['stages']), 'candidate parent diagnostics absent'
        assert result['launcher_exit'] == 0 and result['isolation_pass'], 'boot/isolation failed'
        assert observed['readiness_published'] and observed['packages']['sl'], 'package persistence failed'
        assert observed['active_package_processes'] == 0, 'package processes remain at readiness'
        for prefix in ('', 'after_'):
            assert observed[prefix + 'apt_lists_known'] and observed[prefix + 'apt_lists_scan_complete'], 'apt list observation unavailable'
            assert observed[prefix + 'apt_lists_lz4_valid'] and not observed[prefix + 'apt_lists_zero_lz4'], 'published apt indices are corrupt'
        if phase == 'corrupt-cache-restart':
            assert prepared['corrupt_cache_injected'] and observed['corrupt_cache_repaired'], 'existing corrupt apt index was not repaired before use'

        if phase == 'normal':
            assert not observed['packages']['hello'] and not observed['packages']['cowsay'], 'fixture recovery packages already installed'
        if phase == 'same-image-restart':
            assert all(stage['pending_restore_requested'] == '0' for stage in result['stages']), 'ordinary restart requested recovery'
            assert not observed['pending_exists'], 'ordinary restart unexpectedly queued recovery'
        if phase in ('pending-online', 'pending-retry'):
            assert observed['packages']['hello'] and not observed['pending_exists'], 'online recovery incomplete'
        if phase == 'pending-offline':
            assert prepared['offline_fixture_valid'], 'offline target was already installed or cached'
            assert observed.get('offline_source_effective'), 'offline mirror fixture was not preserved/effective'
            assert observed['pending_exists'] and observed['pending_attempts'] == 1, 'offline recovery intent was not retained'
            assert not observed['packages']['cowsay'] and observed['packages']['hello'], 'offline package state is unexpected'
        if phase == 'pending-retry':
            assert observed['packages']['cowsay'] and observed['pending_attempts'] == 0, 'offline pending intent did not recover'
    assert len(stamps) == 1 and None not in stamps, 'same-image restart rebuilt the agent base'
    offline = phases[3]
    outcome = next(item for item in offline['fixture'] if item.get('event') == 'observed')
    return {'offline_readiness_published': outcome['readiness_published'],
            'offline_pending_survived': outcome['pending_exists'],
            'offline_package_present': outcome.get('packages', {}).get('cowsay'),
            'policy_acceptance': 'PASS: offline readiness retains pending intent; online retry recovers'}


def isolated_env(root, image, port):
    return {'PATH': os.environ.get('PATH', '/usr/local/bin:/usr/bin:/bin'),
            'HOME': str(root / 'home'), 'TMPDIR': str(root / 'tmp'),
            'XDG_CONFIG_HOME': str(root / 'config'), 'XDG_CACHE_HOME': str(root / 'cache'),
            'XDG_RUNTIME_DIR': str(root / 'run'), 'SATURN_HOME': str(root / 'data'),
            'SATURN_IMAGE': image, 'SATURN_BIND': '127.0.0.1', 'SATURN_MODE': 'vm', 'SATURN_PORT': str(port),
            'SATURN_NO_OPEN': '1', 'SATURN_CODEX_OAUTH': 'false', 'SATURN_VERIFY_ISOLATION': '1',
            'SATURN_CPUS': '2', 'SATURN_MEM_MIB': '4096', 'SATURN_DATA_SIZE_GIB': '8'}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--launcher', required=True, type=Path)
    parser.add_argument('--evidence-dir', required=True, type=Path)
    args = parser.parse_args()
    if platform.system() != 'Linux' or platform.machine() != 'x86_64' or not Path('/dev/kvm').is_char_device():
        parser.error('real Linux x86_64 KVM is required; mocks/emulation are not acceptance')
    if os.geteuid() == 0:
        parser.error('run as the normal launcher user, not root')
    if shutil.disk_usage('/tmp').free < 12 * 1024**3:
        parser.error('need 12 GiB free for the disposable image/cache/8 GiB data budget')
    launcher = args.launcher.resolve(strict=True)
    assert launcher.name == 'AppRun' and os.access(launcher, os.X_OK)
    native = launcher.parent / 'usr/bin/saturn-selfhost'
    native_hash = hashlib.sha256(native.read_bytes()).hexdigest()
    root = Path(tempfile.mkdtemp(prefix='boot-readiness-', dir='/tmp')).resolve()
    for directory in ('home', 'tmp', 'config', 'cache', 'run', 'data'):
        (root / directory).mkdir(mode=0o700)
    evidence = args.evidence_dir.resolve()
    evidence.mkdir(parents=True, mode=0o700, exist_ok=True)
    assert not (evidence / 'report.json').exists(), 'refuse to overwrite evidence'
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    env = isolated_env(root, IMAGE, port)
    report = {'tested_head': subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=REPO, text=True).strip(),
              'image': IMAGE, 'platform': platform.platform(), 'launcher_native_sha256': native_hash,
              'guest_cpus': 2, 'guest_mem_mib': 4096, 'data_size_gib': 8,
              'host_free_before_bytes': shutil.disk_usage('/tmp').free,
              'status': 'started', 'phases': [],
              'limitations': ['Controlled disposable fixture; the affected host itself remains unmeasured.',
                              'Source overlay/reseal is restricted to this new disposable cache.',
                              'Guest resources differ from the reported 8 CPU/16000 MiB/60 GiB host.']}
    def run(*command, timeout=240, extra=None):
        return subprocess.run([str(launcher), *command], env={**env, **(extra or {})},
                              capture_output=True, text=True, timeout=timeout)
    attempted = False
    cleanup = False
    handlers = {}
    def interrupted(number, _frame):
        if not cleanup:
            raise RuntimeError('disposable verification interrupted')
    try:
        for number in (signal.SIGTERM, signal.SIGINT):
            handlers[number] = signal.signal(number, interrupted)
        report['active_step'] = 'launcher-version'
        version = run('--launcher-version', timeout=30)
        assert version.returncode == 0 and version.stdout.strip() == 'saturn-selfhost 0.2.35'
        report['launcher_version'] = version.stdout.strip()
        user, token = os.environ.get('BOOT_VM_REGISTRY_USER'), os.environ.get('BOOT_VM_REGISTRY_TOKEN')
        auth = root / 'home/.docker'
        auth.mkdir(mode=0o700)
        auth_file = auth / 'config.json'
        if user and token:
            auth_file.write_text(json.dumps({'auths': {'ghcr.io': {'auth': base64.b64encode((user + ':' + token).encode()).decode()}}}))
            auth_file.chmod(0o600)
        try:
            report['active_step'] = 'pinned-image-pull'
            pulled = run('update', timeout=600, extra={'APPIMAGE': str(launcher), 'APPDIR': str(launcher.parent)})
            assert pulled.returncode == 0, 'pinned image pull failed'
        finally:
            auth_file.unlink(missing_ok=True)
        assert hashlib.sha256(native.read_bytes()).hexdigest() == native_hash, 'pinned launcher changed'
        assert run('--launcher-version', timeout=30).stdout.strip() == 'saturn-selfhost 0.2.35'
        report['active_step'] = 'candidate-staging'
        report['staging'] = stage_candidate(root)
        seal = root / 'cache/saturn-selfhost/rootfs-seal.json'
        for phase in PHASES:
            report['active_step'] = phase
            assert hashlib.sha256(seal.read_bytes()).hexdigest() == report['staging']['source_seal_sha256']
            started = time.monotonic()
            attempted = True
            try:
                boot = run('up', '--no-open', '--no-codex-oauth', timeout=240)
                code = boot.returncode
            except subprocess.TimeoutExpired:
                code = None
            logs = run('logs', '--lines', '20000', timeout=30)
            assert logs.returncode == 0, 'disposable guest logs unavailable'
            result = parse_log(logs.stdout)
            result.update({'phase': phase, 'launcher_exit': code, 'host_elapsed_ms': int((time.monotonic() - started) * 1000)})
            report['phases'].append(result)
            assert run('down', timeout=60).returncode == 0, 'disposable shutdown failed'
            attempted = False
            assert hashlib.sha256(seal.read_bytes()).hexdigest() == report['staging']['source_seal_sha256'], 'candidate source refreshed or changed'
            print(json.dumps({'phase': phase, 'launcher_exit': code, 'stages': result['stages']}), flush=True)
            assert not any(item.get('event') == 'fixture-failed' for item in result['fixture']), 'guest fixture failed'
            assert code == 0 and result['isolation_pass'], 'boot/isolation failed'
        report['active_step'] = 'validate-measurements'
        report['outcomes'] = validate_measurements(report['phases'], report['staging']['runtime']['sha256'])
        report['status'] = 'PASS: durable restarts, isolated recovery and retained offline intent'
    except Exception as error:
        report['status'] = 'FAILED'
        report['failure_type'] = type(error).__name__
        raise RuntimeError('disposable boot verification failed; inspect sanitized report.json') from None
    finally:
        cleanup = True
        if attempted:
            try:
                logs = run('logs', '--lines', '20000', timeout=30)
                report['last_guest_diagnostics'] = parse_log(logs.stdout)
            except Exception:
                report['last_guest_diagnostics'] = 'unavailable'
        try:
            report['cleanup_exit'] = run('down', timeout=60).returncode
            if report['cleanup_exit'] != 0:
                report['status'] = 'FAILED: disposable cleanup'
        except Exception:
            report['cleanup_exit'] = None
            report['status'] = 'FAILED: disposable cleanup'
        report['host_free_after_bytes'] = shutil.disk_usage('/tmp').free
        (evidence / 'report.json').write_text(json.dumps(report, indent=2, sort_keys=True))
        for number, handler in handlers.items():
            signal.signal(number, handler)
    assert report['cleanup_exit'] == 0


if __name__ == '__main__':
    main()
