#!/usr/bin/env python3
"""Exact-head managed-KVM disk-spill regression; synthetic state only.

Stages candidate entrypoint/helper into a fresh pinned official image source.
The Rust runtime bytes stay unchanged. CI requires successful migration25,
real graph, preserved history, private ext4 spill writes and isolated shutdown.
"""
import argparse
import hashlib
import http.client
import io
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import socket
import stat
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parent / 'sqlite_temp'))
from stack_client import Client, operator_token
from guest_import import multipart, protocol_records
from guest_supervisor import OwnedChild

HERE = Path(__file__).resolve().parent / 'sqlite_temp'
REPO = Path(__file__).resolve().parents[2]
MIGRATIONS = REPO / 'saturn/migrations'
SOURCE = 'aa680879fb812bc39e1ecd6e0b06715c34bc27b9'
BUNDLE_VERSION = 'sqlite-gate-split-v1'
LAUNCHER_SHA256 = '10d9450f0c8f10450283093807383393c4873a814163be25ea7fe0f45e2d52c0'
NATIVE_SHA256 = 'ef2c3e05c9e89cff4ac1f3154f5eb89257ab57f337c47ff537ede28455b6746e'
ROWS = 373664
GIB = 1024**3
DATA_SIZE_GIB = 8
HOST_FREE_GIB = 16
LOG_TIMEOUT = 30
# Immutable base image's namespace bootstrap requires >=2 GiB available.
AGENT_ROOT_MIN_FREE_BYTES = 2 * GIB
# Conservative sizing budget, not measured guest usage or a VM acceptance claim.
# Covers ext4 reserved blocks/metadata/journal and synthetic DB staging.
FS_AND_FIXTURE_BUDGET_BYTES = 2 * GIB


def validate_data_size(size_gib):
    if size_gib * GIB - FS_AND_FIXTURE_BUDGET_BYTES < AGENT_ROOT_MIN_FREE_BYTES:
        raise ValueError('disposable /data must leave >=2 GiB for agent namespace bootstrap after overhead budget')

AGENTS = [str(uuid.UUID(int=i + 1)) for i in range(32)]


def bundle_content_manifest():
    files = [Path(__file__).resolve(), REPO / 'docker/entrypoint.sh', REPO / 'docker/agent-ns.py',
             REPO / 'docker/sqlite-temp.py',
             *HERE.glob('*.py'), *MIGRATIONS.glob('*.sql')]
    result = {}
    for path in sorted(files):
        assert path.is_file() and not path.is_symlink(), 'regression inputs must be ordinary files'
        result[str(path.relative_to(REPO))] = hashlib.sha256(path.read_bytes()).hexdigest()
    return result


def redact(text):
    lines = []
    for line in text.splitlines():
        if re.search(r'"request"\s*:', line):
            safe = {'reason': 'proxy-error-unknown', 'level': 'unknown', 'logger': 'unknown',
                    'status': None, 'duration': None, 'module': 'unknown', 'line': None}
            prefix = re.sub(r'\x1b\[[0-9;]*m', '', line.split('{', 1)[0][:1024])
            if 'connect: connection refused' in prefix:
                safe['reason'] = 'connection-refused'
            elif 'i/o timeout' in prefix or 'connection timed out' in prefix:
                safe['reason'] = 'upstream-timeout'
            for level in ('ERROR', 'WARN', 'INFO', 'DEBUG'):
                if re.search(r'\b' + level + r'\b', prefix):
                    safe['level'] = level.lower()
                    break
            if re.search(r'\bhttp\.log\.error\b', prefix):
                safe['logger'] = 'http.log.error'
            try:
                assert len(line) <= 16384
                value = json.loads(line[line.index('{'):])
                status, duration = value.get('status'), value.get('duration')
                if type(status) is int and 100 <= status <= 599:
                    safe['status'] = status
                if type(duration) in (int, float) and 0 <= duration <= 1200:
                    safe['duration'] = duration
                trace = value.get('err_trace')
                match = re.fullmatch(r'reverseproxy\.statusError \(reverseproxy\.go:([1-9][0-9]{0,4})\)',
                                     trace if isinstance(trace, str) else '')
                if match:
                    safe['module'], safe['line'] = 'reverseproxy.statusError', int(match[1])
            except (AssertionError, ValueError, AttributeError):
                pass
            line = 'CADDY_REQUEST ' + json.dumps(safe, separators=(',', ':'))
        lines.append(line)
    text = '\n'.join(lines)
    text = re.sub(r'(?i)(#operator=|Bearer\s+)[^\s\"<>]+', r'\1[REDACTED]', text)
    text = re.sub(r'(?i)((?:secret|token|password|api_key)[A-Za-z_]*\s*[=:]\s*)[^\s,\"<>]+', r'\1[REDACTED]', text)
    # Preserve image/commit identities separately in report.json; never copy raw console secrets.
    return re.sub(r'(?<![a-zA-Z0-9])[a-fA-F0-9]{48,}(?![a-zA-Z0-9])', '[LONG_HEX_REDACTED]', text)


def fingerprint(db):
    digest = hashlib.sha256()
    count = 0
    for row in db.execute('SELECT seq,id,agent_id,message_json,message_id,from_label,created_at FROM agent_history ORDER BY seq'):
        digest.update(json.dumps(row, separators=(',', ':')).encode())
        count += 1
    return {'history_rows': count, 'history_sha256': digest.hexdigest(),
            'messages': db.execute('SELECT COUNT(*) FROM messages').fetchone()[0]}


def make_fixture(root, rows=ROWS):
    path = root / 'synthetic.db'
    db = sqlite3.connect(path)
    db.execute('PRAGMA foreign_keys=ON')
    db.execute('CREATE TABLE schema_migrations (id INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL)')
    for sql in sorted(MIGRATIONS.glob('*.sql')):
        if int(sql.name.split('_')[0]) > 24:
            continue
        number = int(sql.name.split('_')[0])
        db.executescript(sql.read_text())
        db.execute('INSERT INTO schema_migrations VALUES (?,0)', (number,))
        db.commit()
    db.execute("INSERT INTO users VALUES ('diagnostic-user','SQLite synthetic diagnostic',NULL,0)")
    for i, agent in enumerate(AGENTS):
        db.execute('INSERT INTO agents (id,title,status,last_activity,created_at) VALUES (?,?,?,0,0)',
                   (agent, f'Synthetic {i}', 'errored'))
    payload = json.dumps({'role': 'assistant', 'content': 'synthetic history ' + 'x' * 512})
    db.executemany('INSERT INTO agent_history (seq,id,agent_id,message_json,from_label,created_at) VALUES (?,?,?,?,?,?)',
                   ((i + 1, str(uuid.UUID(int=1000 + i)), AGENTS[i % 32], payload, 'self', i)
                    for i in range(rows)))
    db.executemany('INSERT INTO messages (id,to_agent,msg_type,payload,processed,created_at,sender_kind,sender_id) VALUES (?,?,?,?,?,?,?,?)',
                   ((str(uuid.UUID(int=1000000 + i)), AGENTS[(i // 32) % 32], 'standard', 'synthetic', 1, i,
                     'agent', AGENTS[i % 32]) for i in range(rows)))
    db.commit()
    assert db.execute('PRAGMA integrity_check').fetchone()[0] == 'ok'
    before = fingerprint(db)
    assert db.execute('SELECT MAX(id) FROM schema_migrations').fetchone()[0] == 24
    assert not db.execute("SELECT 1 FROM sqlite_master WHERE name='idx_agent_history_seq'").fetchone()
    db.close()
    archive = root / 'synthetic-import.tar.gz'
    with tarfile.open(archive, 'w:gz') as tar:
        tar.add(path, arcname='saturn.db', recursive=False)
    return archive, before


def source_fingerprint(root):
    result = {}
    def walk(path):
        meta = path.lstat()
        name = str(path.relative_to(root)) if path != root else ''
        if stat.S_ISLNK(meta.st_mode):
            value = f'link:{meta.st_mode}:{os.readlink(path)}'
        elif stat.S_ISREG(meta.st_mode):
            digest = hashlib.sha256()
            with path.open('rb') as file:
                while chunk := file.read(65536):
                    digest.update(chunk)
            value = f'file:{meta.st_mode}:{digest.hexdigest()}'
        else:
            value = f'node:{meta.st_mode}:{meta.st_rdev}'
        result[name] = value
        if stat.S_ISDIR(meta.st_mode):
            for child in path.iterdir():
                walk(child)
    walk(root)
    return result


def instrument_disposable(root, archive=None, manifest=None):
    candidates = [root / 'cache/saturn-selfhost/rootfs',
                  root / 'home/Library/Caches/saturn-selfhost/rootfs']
    matches = [candidate for candidate in candidates if candidate.is_dir()]
    assert len(matches) == 1, 'unsupported isolated cache layout; no search of real HOME/config performed'
    cache = matches[0]
    assert root in cache.resolve().parents and not cache.is_symlink()
    binary = cache / 'usr/local/bin/saturn'
    assert root in binary.resolve(strict=True).parents and not binary.is_symlink()
    assert stat.S_ISREG(binary.stat().st_mode), 'runtime must be a regular executable'
    seal = cache.parent / 'rootfs-seal.json'
    if seal.exists():
        assert json.loads(seal.read_text()) == source_fingerprint(cache), 'original source seal mismatch'
    staged = {}
    # The entrypoint takes its layout from the anchor script; they ship as a pair.
    for source, target in [(REPO / 'docker/entrypoint.sh', cache / 'usr/local/bin/entrypoint.sh'),
                           (REPO / 'docker/agent-ns.py', cache / 'usr/local/bin/agent-ns.py'),
                           (REPO / 'docker/sqlite-temp.py', cache / 'usr/local/bin/sqlite-temp.py')]:
        assert not target.is_symlink() and root in target.parent.resolve().parents
        shutil.copyfile(source, target)
        os.chmod(target, 0o644 if source.name == 'sqlite-temp.py' else 0o755)
        staged[str(source.relative_to(REPO))] = hashlib.sha256(target.read_bytes()).hexdigest()
    diagnostic = cache / 'app/diag338'
    assert not diagnostic.exists() and root in diagnostic.parent.resolve().parents
    diagnostic.mkdir(mode=0o755)
    for name in ('trace_core.py', 'core_workload.py', 'guest_import.py', 'guest_supervisor.py', 'stack_client.py'):
        shutil.copyfile(HERE / name, diagnostic / name)
        os.chmod(diagnostic / name, 0o644)
    if manifest is not None:
        assert archive is not None
        shutil.copyfile(archive, diagnostic / 'synthetic-import.tar.gz')
        (diagnostic / 'import.json').write_text(json.dumps(manifest, separators=(',', ':')))
        for name in ('synthetic-import.tar.gz', 'import.json'):
            os.chmod(diagnostic / name, 0o444)
        entry = cache / 'usr/local/bin/entrypoint.sh'
        entry.rename(entry.with_name('entrypoint.sqlite-original'))
        entry.write_text('#!/bin/sh\nexec /usr/bin/python3 /app/diag338/guest_supervisor.py\n')
        entry.chmod(0o755)
    original_hash = hashlib.sha256(binary.read_bytes()).hexdigest()
    original = binary.with_name('saturn.diag338-original')
    assert not original.exists()
    binary.rename(original)
    binary.write_text("#!/usr/bin/python3\nimport os\nos.execv('/usr/bin/python3', ['/usr/bin/python3', '/app/diag338/trace_core.py', '/usr/local/bin/saturn.diag338-original'])\n")
    os.chmod(binary, 0o755)
    # Reseal ONLY our new disposable source; the backend remains read-only.
    if seal.exists():
        seal.write_text(json.dumps(source_fingerprint(cache), separators=(',', ':')))
        os.chmod(seal, 0o600)
    return {'candidate_files_sha256': staged, 'diagnostic_source_modified': True, 'runtime_original_sha256': original_hash,
            'wrapper_sha256': hashlib.sha256(binary.read_bytes()).hexdigest(),
            'trace_helper_sha256': hashlib.sha256((diagnostic / 'trace_core.py').read_bytes()).hexdigest(),
            'guest_import': manifest,
            'diagnostic_files_sha256': {path.name: hashlib.sha256(path.read_bytes()).hexdigest()
                                        for path in diagnostic.iterdir()},
            'core_helper_sha256': hashlib.sha256((diagnostic / 'core_workload.py').read_bytes()).hexdigest(),
            'modified_files': ['usr/local/bin/saturn (wrapper; original renamed, bytes unchanged)',
                               'app/diag338/trace_core.py', 'app/diag338/core_workload.py',
                               'rootfs-seal.json (only when present)']}


def self_test():
    with tempfile.TemporaryDirectory(prefix='s338-selftest-') as temp:
        root = Path(temp)
        archive, before = make_fixture(root, 4096)
        db = sqlite3.connect(root / 'synthetic.db')
        db.executescript((MIGRATIONS / '025_history_order.sql').read_text())
        assert fingerprint(db) == before
        assert len(list(db.execute('SELECT sender_id,to_agent,COUNT(*) FROM messages GROUP BY sender_kind,sender_id,to_agent'))) == 1024
        db.close()
        staged_root = root / 'staged-contract'
        staged_root.mkdir()
        staged_bundle_self_test(staged_root, archive)
        launcher_deadline_self_test(root)
        launcher_lifecycle_self_test(root)
        cache = root / 'cache/saturn-selfhost/rootfs'
        (cache / 'usr/local/bin').mkdir(parents=True)
        (cache / 'app').mkdir()
        binary = cache / 'usr/local/bin/saturn'
        binary.write_bytes(b'unchanged-synthetic-binary')
        binary.chmod(0o755)
        seal = cache.parent / 'rootfs-seal.json'
        seal.write_text(json.dumps(source_fingerprint(cache)))
        instrument_disposable(root)
        assert binary.with_name('saturn.diag338-original').read_bytes() == b'unchanged-synthetic-binary'
        assert json.loads(seal.read_text()) == source_fingerprint(cache)
        # No fallback from an unknown cache path into real HOME/config.
        try:
            instrument_disposable(root / 'unrecognized-layout')
            raise RuntimeError('unknown cache layout accepted')
        except AssertionError:
            pass
    assert '#operator=[REDACTED]' in redact('url#operator=' + 'f' * 64)
    print('SELF_TEST=PASS (host fixture/transport only; not VM/disk-spill proof)')


def runtime_evidence(raw_log):
    """Only runtime-exec-scoped syscalls count; Python probe never satisfies gates."""
    report = {}
    runtime_phase = False
    runtime_writes = []
    runtime_failures = []
    runtime_write_failures = []
    runtime_trace_errors = []
    mount_records = []
    private_temp_ready = []
    for line in raw_log.splitlines():
        if line.startswith('SQLITE338_CORE '):
            try:
                record = json.loads(line.removeprefix('SQLITE338_CORE '))
                if record.get('kind') == 'temp-mounts':
                    mount_records.extend(record['mounts'])
                if record.get('kind') == 'temp-candidate' and record.get('path') == '/data/state/sqlite-tmp':
                    private_temp_ready.append(record)
                if record.get('kind') == 'identity':
                    runtime_phase = False
                elif record.get('kind') == 'runtime-exec':
                    runtime_phase = True
            except ValueError:
                pass
        elif runtime_phase and line.startswith('SQLITE338_TRACE '):
            try:
                record = json.loads(line.removeprefix('SQLITE338_TRACE '))
                if record.get('kind') == 'trace-error':
                    runtime_trace_errors.append(record)
                elif record.get('kind') == 'temp-file-write':
                    runtime_writes.append(record)
                elif record.get('kind') == 'temp-file-write-error':
                    runtime_write_failures.append(record)
                elif record.get('error') and record.get('call') in ('open', 'openat') and record.get('error') != 'ENOENT':
                    runtime_failures.append(record)
            except ValueError:
                pass
    report['mount_records'] = mount_records
    report['private_temp_ready'] = private_temp_ready
    report['runtime_temp_file_spill_observed'] = bool(runtime_writes)
    report['runtime_temp_writes'] = runtime_writes
    report['runtime_temp_open_failures'] = runtime_failures
    report['runtime_temp_write_failures'] = runtime_write_failures
    report['runtime_trace_errors'] = runtime_trace_errors
    return report


def launcher_install_env(launcher):
    assert launcher.is_file() and not launcher.is_symlink()
    return {'APPIMAGE': str(launcher), 'APPDIR': str(launcher.parent)}


def verify_launcher_pins(launcher):
    assert hashlib.sha256(launcher.read_bytes()).hexdigest() == LAUNCHER_SHA256
    native = launcher.parent / 'usr/bin/saturn-selfhost'
    assert hashlib.sha256(native.read_bytes()).hexdigest() == NATIVE_SHA256


def staged_bundle_self_test(root, archive):
    """Actual permanent guest bundle/manifest/seal, not a VM acceptance test."""
    cache = root / 'cache/saturn-selfhost/rootfs'
    (cache / 'usr/local/bin').mkdir(parents=True)
    (cache / 'app').mkdir()
    binary = cache / 'usr/local/bin/saturn'
    original = b'unchanged-synthetic-binary'
    binary.write_bytes(original)
    binary.chmod(0o755)
    seal = cache.parent / 'rootfs-seal.json'
    seal.write_text(json.dumps(source_fingerprint(cache)))
    run_id, data = '3' * 32, archive.read_bytes()
    boundary = 's338-' + run_id
    body = multipart(data, boundary)
    manifest = {'run_id': run_id, 'origin': 'http://127.0.0.1:37663', 'boundary': boundary,
                'archive_bytes': len(data), 'archive_sha256': hashlib.sha256(data).hexdigest(),
                'body_bytes': len(body), 'body_sha256': hashlib.sha256(body).hexdigest()}
    record = instrument_disposable(root, archive, manifest)
    diagnostic = cache / 'app/diag338'
    assert record['guest_import'] == manifest
    assert (cache / 'usr/local/bin/entrypoint.sh').read_text() == '#!/bin/sh\nexec /usr/bin/python3 /app/diag338/guest_supervisor.py\n'
    for name in ('guest_supervisor.py', 'guest_import.py', 'stack_client.py', 'trace_core.py', 'core_workload.py'):
        assert (diagnostic / name).read_bytes() == (HERE / name).read_bytes()
    assert (diagnostic / 'synthetic-import.tar.gz').read_bytes() == archive.read_bytes()
    assert json.loads((diagnostic / 'import.json').read_text()) == manifest
    assert json.loads(seal.read_text()) == source_fingerprint(cache)
    assert binary.with_name('saturn.diag338-original').read_bytes() == original
    print('STAGED_BUNDLE_SELF_TEST=PASS (permanent guest bundle/manifest/seal; not VM proof)')


def run_owned_launcher(launcher, command, env, evidence, *, timeout, work_deadline,
                       cleanup_deadline, cleanup_started, stopped, clock=time.monotonic,
                       child_factory=None):
    """The cutoff precedes Popen; constructor latency never refreshes any budget."""
    if stopped() and not cleanup_started:
        raise InterruptedError('operator-stop')
    now = clock()
    until = min(now + timeout, cleanup_deadline - 12 if cleanup_started else work_deadline)
    if now >= until:
        raise TimeoutError('launcher-stopped-or-timeout')
    child = (OwnedChild if child_factory is None else child_factory)(
        [str(launcher), *command], env=env, capture=True, cap=4 * 1024 * 1024)
    authority_lost = False
    try:
        # Ownership is published even when construction consumed the remaining time.
        if (stopped() and not cleanup_started) or clock() >= until:
            raise TimeoutError('launcher-stopped-or-timeout')
        while not child.done():
            child.read()
            if (stopped() and not cleanup_started) or clock() >= until:
                raise TimeoutError('launcher-stopped-or-timeout')
            time.sleep(.02)
        if (stopped() and not cleanup_started) or clock() >= until:
            raise TimeoutError('launcher-stopped-or-timeout')
        child.read()  # Last bounded, nonblocking drain; cap/read failures retain owned cleanup.
        if command and command[0] == 'up':
            if stopped() or clock() >= until:
                raise TimeoutError('launcher-stopped-or-timeout')
            status = os.waitid(os.P_PID, child.process.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
            if status is not None and status.si_code == os.CLD_EXITED and status.si_status == 0:
                if stopped() or clock() >= until:
                    raise TimeoutError('launcher-stopped-or-timeout')
                pid, raw_status = os.waitpid(child.process.pid, os.WNOHANG)
                if pid != child.process.pid:
                    raise RuntimeError('launcher-success-reap-unavailable')
                # Publish the actual reap before assertions/IO can raise. Never signal
                # the numeric process group after releasing this root's PID epoch.
                child.process.returncode = os.waitstatus_to_exitcode(raw_status)
                child.waited = True
                assert child.process.returncode == 0, 'launcher-success-status-changed'
    except ChildProcessError:
        authority_lost = True
        raise RuntimeError('launcher-reap-authority-lost') from None
    finally:
        try:
            if authority_lost:
                # ECHILD is not a successful wait, and cannot authorize killpg.
                if child.process.stdout:
                    child.process.stdout.close()
            else:
                try:
                    code = child.close()
                except ChildProcessError:
                    raise RuntimeError('launcher-reap-authority-lost') from None
        finally:
            with (evidence / 'launcher.log').open('a') as output:
                output.write(redact(child.output.decode(errors='replace')) + '\n')
    if (stopped() and not cleanup_started) or clock() >= until:
        raise TimeoutError('launcher-stopped-or-timeout')
    return subprocess.CompletedProcess(command, code, child.output.decode(errors='replace'), '')


def await_host_import_restart(run, *, deadline, stopped, clock=time.monotonic, pause=time.sleep):
    """Import 200 is staging, not recovery; require the trusted fresh runtime epoch."""
    previous = (0, 0)
    while True:
        if stopped() or clock() >= deadline:
            raise TimeoutError('host-import-recovery-stopped-or-timeout')
        logs = run('logs', '--lines', '10000', timeout=min(LOG_TIMEOUT, deadline - clock()), deadline=deadline)
        if stopped() or clock() >= deadline:
            raise TimeoutError('host-import-recovery-stopped-or-timeout')
        assert logs.returncode == 0, 'host-import-recovery-log-command-failed'
        restarts = runtime_execs = 0
        for line in (logs.stdout + '\n' + logs.stderr).splitlines():
            if 'canvas-import restart' in line:
                assert line == '[entrypoint] canvas-import restart — relaunching Saturn only', 'malformed restart evidence'
                restarts += 1
            if line.startswith('SQLITE338_CORE '):
                value = json.loads(line.removeprefix('SQLITE338_CORE '))
                assert type(value) is dict, 'malformed runtime epoch evidence'
                if value.get('kind') == 'runtime-exec':
                    assert set(value) == {'kind', 'runtime_binary_unchanged'} and value['runtime_binary_unchanged'] is True, 'invalid runtime epoch evidence'
                    runtime_execs += 1
        assert restarts <= 1, 'duplicate import restart'
        assert restarts >= previous[0] and runtime_execs >= previous[1], 'runtime epoch evidence regressed'
        previous = restarts, runtime_execs
        if stopped() or clock() >= deadline:
            raise TimeoutError('host-import-recovery-stopped-or-timeout')
        if restarts == 1 and runtime_execs >= 2:
            return {'import_restart_count': restarts, 'runtime_execs': runtime_execs}
        pause(min(.2, max(0, deadline - clock())))


def launcher_lifecycle_self_test(root):
    """Actual command roots, not another daemon/group mechanism experiment."""
    from unittest.mock import patch
    evidence = root / 'lifecycle-evidence'; evidence.mkdir()
    launcher = root / 'lifecycle-launcher'
    launcher.write_text('#!' + sys.executable + "\nimport os,signal,sys,time\nmode=sys.argv[2]\n"
                        "if mode=='nonzero': raise SystemExit(7)\n"
                        "if mode=='signaled': os.kill(os.getpid(),signal.SIGTERM)\n"
                        "if mode=='unfinished': time.sleep(5)\n"
                        "print('safe fixture completion',flush=True)\n")
    launcher.chmod(0o700)
    original_killpg, original_waitid, original_waitpid = os.killpg, os.waitid, os.waitpid
    for mode in ('success', 'non-up', 'nonzero', 'signaled', 'unfinished', 'output-fault',
                 'lost-authority', 'pipe-fault', 'pre-TERM', 'pre-INT', 'post-TERM', 'post-INT'):
        children, signals, stopped, fired, published, old_handlers = [], [], False, False, False, {}
        completed_waits = 0
        def stop(_sig, _frame):
            nonlocal stopped
            stopped = True
        def factory(*args, **kwargs):
            nonlocal published
            child = OwnedChild(*args, **kwargs); children.append(child)
            if mode != 'unfinished':
                until = time.monotonic() + 2
                while not child.done():
                    assert time.monotonic() < until, 'local fixture root timeout'
                    time.sleep(.001)
            if mode == 'lost-authority':
                pid, _ = original_waitpid(child.process.pid, 0)
                assert pid == child.process.pid
            if mode == 'output-fault':
                original_read = child.read
                def fault_read():
                    nonlocal fired
                    if not fired:
                        fired = True
                        raise OSError('controlled-output-fault')
                    return original_read()
                child.read = fault_read
            if mode == 'pipe-fault':
                stream = child.process.stdout
                class PipeFault:
                    def __getattr__(self, name): return getattr(stream, name)
                    def close(self):
                        stream.close()
                        raise OSError('controlled-pipe-close')
                child.process.stdout = PipeFault()
            published = True
            return child
        def killpg(pid, sig):
            assert children and pid == children[0].process.pid
            signals.append(sig)
            return original_killpg(pid, sig)
        def waitid(*args):
            nonlocal completed_waits
            value = original_waitid(*args)
            if published and value is not None:
                completed_waits += 1
                # First is the completion poll; second is the explicit handoff
                # status read immediately before the fresh waitpid stop check.
                if mode.startswith('pre-') and completed_waits == 2 and not fired:
                    nonlocal_fired()
            return value
        def nonlocal_fired():
            nonlocal fired
            fired = True
            os.kill(os.getpid(), signal.SIGTERM if mode.endswith('TERM') else signal.SIGINT)
        def waitpid(pid, flags):
            value = original_waitpid(pid, flags)
            if mode.startswith('post-') and value[0] == pid and not fired:
                nonlocal_fired()
            return value
        error = None
        try:
            for sig in (signal.SIGTERM, signal.SIGINT):
                old_handlers[sig] = signal.signal(sig, stop)
            with patch.object(os, 'killpg', killpg), patch.object(os, 'waitid', waitid), patch.object(os, 'waitpid', waitpid):
                now = time.monotonic()
                try:
                    result = run_owned_launcher(launcher, ('logs' if mode == 'non-up' else 'up', mode),
                        {'PATH': '/usr/bin:/bin'}, evidence, timeout=.025 if mode == 'unfinished' else 3,
                        work_deadline=now + 4, cleanup_deadline=now + 20,
                        cleanup_started=False, stopped=lambda: stopped, child_factory=factory)
                except (OSError, RuntimeError, TimeoutError) as caught:
                    error = caught
        finally:
            for sig, handler in old_handlers.items(): signal.signal(sig, handler)
        assert len(children) == 1
        child = children[0]
        assert child.process.stdout.closed
        try:
            original_waitpid(child.process.pid, os.WNOHANG)
            raise AssertionError('local launcher root not reaped')
        except ChildProcessError:
            pass
        if mode == 'lost-authority':
            assert str(error) == 'launcher-reap-authority-lost' and not child.waited and not signals
        else:
            assert child.waited
            if mode in ('success', 'pipe-fault', 'post-TERM', 'post-INT'):
                assert child.process.returncode == 0 and not signals
            else:
                assert signals, 'failed/non-UP command lost original group cleanup'
        if mode in ('success', 'non-up', 'nonzero', 'signaled'):
            assert error is None
            assert result.returncode == {'nonzero': 7, 'signaled': -signal.SIGTERM}.get(mode, 0)
        else:
            assert error is not None
        if mode.startswith(('pre-', 'post-')):
            assert stopped and fired and isinstance(error, TimeoutError), 'stop allowed follow-up'
    print('LAUNCHER_LIFECYCLE_SELF_TEST=PASS (12 actual-root status/stop/authority/pipe cases; no VM)')


def launcher_deadline_self_test(root):
    """Controlled constructor clock delay, real owned child/reap, no VM/tool."""
    evidence = root / 'deadline-evidence'
    evidence.mkdir()
    for cleanup_started, cutoff in ((False, 101.0), (True, 108.0)):
        clock = type('Clock', (), {'now': 100.0})()
        children = []
        def factory(*args, **kwargs):
            child = OwnedChild(*args, **kwargs)
            children.append(child)
            # Simulate setup crossing the absolute work or cleanup-reserve cutoff.
            clock.now = cutoff + .01
            original_read, original_close = child.read, child.close
            child.closing = False
            def read():
                assert child.closing, 'expired constructor permitted active read/follow-up'
                return original_read()
            def close():
                child.closing = True
                return original_close()
            child.read, child.close = read, close
            return child
        try:
            run_owned_launcher(sys.executable, ('-c', 'import time;time.sleep(5)'),
                {'PATH': '/usr/bin:/bin'}, evidence, timeout=30, work_deadline=101,
                cleanup_deadline=120, cleanup_started=cleanup_started, stopped=lambda: False,
                clock=lambda: clock.now, child_factory=factory)
            raise AssertionError('constructor refreshed absolute cutoff')
        except TimeoutError:
            pass
        assert len(children) == 1 and children[0].waited and children[0].process.stdout.closed
        try:
            os.waitpid(children[0].process.pid, os.WNOHANG)
            raise AssertionError('owned launcher not reaped')
        except ChildProcessError:
            pass
    # No launch after expiry, including cleanup: the caller must proceed to other finalizers.
    from unittest.mock import patch
    with patch(__name__ + '.OwnedChild', side_effect=AssertionError('expired launch')) as spawn:
        try:
            run_owned_launcher(sys.executable, (), {}, evidence, timeout=30,
                work_deadline=101, cleanup_deadline=120, cleanup_started=True,
                stopped=lambda: False, clock=lambda: 108,
                child_factory=spawn)
            raise AssertionError('expired cleanup accepted')
        except TimeoutError:
            pass
        spawn.assert_not_called()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--self-test', action='store_true')
    parser.add_argument('--upload-path', choices=('guest', 'host'), default='guest')
    parser.add_argument('--launcher', type=Path)
    parser.add_argument('--host-free-gib', type=int, default=HOST_FREE_GIB, choices=range(12, 65),
                        help='host headroom only; CI12GiB budget is separate from conservative human16GiB default')
    parser.add_argument('--image', help='Explicit affected immutable OCI reference, registry/repo@sha256:...')
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return
    if not args.launcher or not args.image or not re.fullmatch(r'[^\s@]+@sha256:[0-9a-f]{64}', args.image):
        parser.error('--launcher /absolute/path --image immutable OCI reference required')
    if os.geteuid() == 0:
        parser.error('run as the normal launcher user, not sudo/root')
    launcher = args.launcher.expanduser().resolve(strict=True) if args.launcher else None
    if launcher and (not launcher.is_file() or not os.access(launcher, os.X_OK)):
        parser.error('launcher must be an executable file')
    validate_data_size(DATA_SIZE_GIB)
    if shutil.disk_usage('/tmp').free < args.host_free_gib * GIB:
        parser.error(f'need at least {args.host_free_gib} GiB free at /tmp (conservative image/cache/data headroom)')
    fixture_started = time.monotonic()
    work_deadline = fixture_started + 1110
    cleanup_deadline = fixture_started + 1200
    root = Path(tempfile.mkdtemp(prefix='s338-', dir='/tmp')).resolve()
    os.chmod(root, 0o700)
    for directory in ('home', 'config', 'cache', 'run', 'tmp', 'data', 'evidence'):
        (root / directory).mkdir(mode=0o700)
    evidence = root / 'evidence'
    report = {'upload_path': 'guest-loopback' if args.upload_path == 'guest' else 'host-forwarded-large-upload',
              'transport_nonblocking_by_policy': args.upload_path == 'host', 'bundle_source': SOURCE, 'bundle_version': BUNDLE_VERSION,
              'bundle_content_sha256': bundle_content_manifest(), 'platform': platform.platform(), 'machine': platform.machine(),
              'image_requested': args.image,
              'tested_head': subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=REPO, text=True).strip(),
              'host_tmp_free_bytes': shutil.disk_usage('/tmp').free,
              'host_memory': Path('/proc/meminfo').read_text().splitlines()[:3], 'fixture_rows': ROWS, 'disposable_data_size_gib': DATA_SIZE_GIB,
              'host_free_guard_gib': args.host_free_gib,
              'agent_root_min_free_bytes': AGENT_ROOT_MIN_FREE_BYTES,
              'fs_and_fixture_budget_bytes_not_measurement': FS_AND_FIXTURE_BUDGET_BYTES, 'status': 'started', 'runtime_temp_file_spill_observed': False,
              'limitations': ['No core guest shell exists in the supported launcher.',
                              'Diagnostic wrapper changes ONLY disposable source; original runtime bytes are preserved.',
                              'Runtime SQLite compile options are not exposed by the current runtime API; Python compile options are explicitly separate.',
                              'Python host SQLite fixture construction is NOT runtime SQLite or VM-spill evidence.']}
    # Never inherit SATURN_*, real HOME/XDG, mounted folders, providers or registry credentials.
    env = {'PATH': os.environ.get('PATH', '/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin'),
           'HOME': str(root / 'home'), 'TMPDIR': str(root / 'tmp'),
           'XDG_CONFIG_HOME': str(root / 'config'), 'XDG_CACHE_HOME': str(root / 'cache'),
           'XDG_RUNTIME_DIR': str(root / 'run'), 'SATURN_HOME': str(root / 'data'),
           'SATURN_IMAGE': args.image, 'SATURN_BIND': '127.0.0.1', 'SATURN_MODE': 'vm', 'SATURN_NO_OPEN': '1',
           'SATURN_CODEX_OAUTH': 'false', 'SATURN_CPUS': '2', 'SATURN_MEM_MIB': '4096',
           'SATURN_DATA_SIZE_GIB': str(DATA_SIZE_GIB)}
    # Standalone packaged native executables may need their supplied library search path.
    for name in ('LD_LIBRARY_PATH', 'DYLD_LIBRARY_PATH'):
        if name in os.environ:
            env[name] = os.environ[name]
    with socket.socket() as sock:
        sock.bind(('127.0.0.1', 0))
        port = sock.getsockname()[1]
    env['SATURN_PORT'] = str(port)

    stopped = False
    active_clients = []
    cleanup_started = False

    def run(*command, timeout=600, deadline=None):
        return run_owned_launcher(launcher, command, env, evidence, timeout=timeout,
            work_deadline=min(work_deadline, deadline) if deadline is not None else work_deadline, cleanup_deadline=cleanup_deadline,
            cleanup_started=cleanup_started, stopped=lambda: stopped)

    registry_user = os.environ.get('SQLITE_VM_REGISTRY_USER')
    registry_token = os.environ.get('SQLITE_VM_REGISTRY_TOKEN')
    if registry_user and registry_token:
        import base64
        auth_dir = root / 'home/.docker'
        auth_dir.mkdir(mode=0o700)
        auth_file = auth_dir / 'config.json'
        auth_file.write_text(json.dumps({'auths': {'ghcr.io': {'auth': base64.b64encode(
            (registry_user + ':' + registry_token).encode()).decode()}}}))
        auth_file.chmod(0o600)
    attempted_up = False
    cleanup_started = False
    previous_handlers = {}

    def interrupted(signum, _frame):
        report['termination_signal'] = signal.Signals(signum).name
        # A second soft signal must not interrupt bounded cleanup. SIGKILL or
        # runner destruction cannot be handled and cannot guarantee shutdown.
        nonlocal stopped
        stopped = True
        for connection in active_clients:
            connection.interrupt()

    try:
        for signum in (signal.SIGTERM, signal.SIGINT):
            previous_handlers[signum] = signal.signal(signum, interrupted)
        verify_launcher_pins(launcher)
        env.update(launcher_install_env(launcher))
        report['native_launcher_sha256'] = NATIVE_SHA256
        report['launcher_file_sha256'] = hashlib.sha256(launcher.read_bytes()).hexdigest()
        version = run('--launcher-version', timeout=30)
        report['launcher_version'] = redact(version.stdout.strip())
        report['launcher_version_exit'] = version.returncode
        if version.returncode:
            raise RuntimeError('launcher version preflight failed before fixture/VM')
        assert version.stdout.strip() == 'saturn-selfhost 0.2.33', 'known matching baseline launcher required'
        report['launcher_compatibility_preflight'] = 'pass'
        archive, before = make_fixture(root)
        report['before'] = before
        print(f'DISPOSABLE_ROOT={root}', flush=True)
        print('Synthetic fixture ready. Booting ONLY isolated diagnostic VM; no live state is addressed.', flush=True)
        print('Image pull/boot output is captured; each up has a 10-minute outer timeout.', flush=True)
        origin = f'http://127.0.0.1:{port}'
        run_id = uuid.uuid4().hex
        data = archive.read_bytes()
        body_data = multipart(data, 's338-' + run_id)
        manifest = {'run_id': run_id, 'origin': origin, 'boundary': 's338-' + run_id,
                    'archive_bytes': len(data), 'archive_sha256': hashlib.sha256(data).hexdigest(),
                    'body_bytes': len(body_data), 'body_sha256': hashlib.sha256(body_data).hexdigest()}
        report['fixture_manifest'] = manifest
        report['stopped_update_exit'] = run('update', timeout=300).returncode
        assert report['stopped_update_exit'] == 0
        verify_launcher_pins(launcher)
        report['instrumentation'] = instrument_disposable(root, archive if args.upload_path == 'guest' else None,
                                                          manifest if args.upload_path == 'guest' else None)
        attempted_up = True
        report['diagnostic_boot_exit'] = run('up', '--no-open', '--no-codex-oauth').returncode
        assert report['diagnostic_boot_exit'] == 0
        verify_launcher_pins(launcher)
        client = Client(origin, deadline=work_deadline, stopped=lambda: stopped)
        active_clients.append(client)
        recovery_deadline = None
        if args.upload_path == 'guest':
            until = min(work_deadline, time.monotonic() + 480)
            observed_progress = []
            while True:
                logs = run('logs', '--lines', '10000', timeout=LOG_TIMEOUT)
                raw = logs.stdout + '\n' + logs.stderr
                records = protocol_records(raw, manifest, complete=False)
                for row in records['PROGRESS'][len(observed_progress):]:
                    observed_progress.append({'ordinal': row['ordinal'], 'guest_elapsed_ms': row['elapsed_ms'],
                                              'host_elapsed_ms': int((time.monotonic() - fixture_started) * 1000)})
                report['guest_import_observations'] = {kind: records[kind] for kind in ('OWNER', 'CLIENT', 'PROGRESS')}
                report['guest_progress_host_receipts'] = observed_progress
                if records['REAP']:
                    report['guest_import_protocol'] = protocol_records(raw, manifest)
                    report['import_status'] = records['RESULT'][0]['import_status']
                    assert raw.count('canvas-import restart') == 1
                    runtime_execs = sum('"kind":"runtime-exec"' in line.replace(' ', '') for line in raw.splitlines())
                    assert runtime_execs >= 2, 'fresh Rust exec after import required'
                    report['import_restart_count'], report['runtime_execs'] = 1, runtime_execs
                    break
                assert not stopped and time.monotonic() < until, 'guest import protocol timed out'
                time.sleep(.5)
        else:
            status, _, body = client.request('POST', '/api/v1/login', {'display_name': 'Diagnostic empty'})
            report['login_status'] = status
            if status != 200:
                raise RuntimeError('disposable login failed')
            # Operator capability is read ONLY from freshly-created, guarded diagnostic secrets.
            token = operator_token(root, optional=True)
            if token:
                report['operator_status'] = client.request('POST', '/api/v1/operator/session', {'token': token})[0]
            boundary = manifest['boundary']
            body_data = multipart(archive.read_bytes(), boundary)
            status, _, response = client.request_bytes('POST', '/api/v1/canvas/import', body_data,
                extra_headers={'Content-Type': f'multipart/form-data; boundary={boundary}'})
            report['import_status'] = status
            report['import_response_bytes'] = len(response)
            if report['import_status'] != 200:
                raise RuntimeError('synthetic import rejected')
            recovery_deadline = min(work_deadline, time.monotonic() + 150)
            report.update(await_host_import_restart(run, deadline=recovery_deadline, stopped=lambda: stopped))
        client.cookies = {k: v for k, v in client.cookies.items() if k == 'saturn_operator'}
        deadline = recovery_deadline if recovery_deadline is not None else min(work_deadline, time.monotonic() + 150)
        if recovery_deadline is not None:
            client.deadline = deadline
        while True:
            try:
                status, _, _ = client.request('POST', '/api/v1/login', {'display_name': 'SQLite synthetic diagnostic', 'existing': True})
                if status == 200:
                    if recovery_deadline is not None:
                        assert not stopped and time.monotonic() < deadline, 'host import recovery stopped or expired'
                    break
            except (OSError, http.client.HTTPException):
                pass
            assert not stopped and time.monotonic() < deadline, 'runtime did not recover after import'
            time.sleep(.2)
        if recovery_deadline is not None:
            assert not stopped and time.monotonic() < deadline, 'host import recovery stopped or expired'
            client.deadline = work_deadline
        token = operator_token(root)
        report['host_operator_status'] = client.request('POST', '/api/v1/operator/session', {'token': token})[0]
        token = None
        assert report['host_operator_status'] == 204
        status, _, body = client.request('GET', '/api/v1/graph')
        report['graph_status'] = status
        if status != 200:
            raise RuntimeError('populated real graph returned non-200')
        graph = json.loads(body)
        report['graph_nodes'] = len(graph['nodes'])
        report['graph_edges'] = len(graph['edges'])
        report['graph_message_count'] = sum(edge['message_count'] for edge in graph['edges'])
        assert {node['id'] for node in graph['nodes']} == set(AGENTS), 'unexpected graph nodes'
        assert sum(edge['message_count'] for edge in graph['edges']) == ROWS, 'graph message total changed'
        status, _, body = client.request('GET', '/api/v1/canvas/export')
        report['export_status'] = status
        # Client intentionally caps export at 32 MiB compressed; fixture compresses below this.
        if status != 200:
            raise RuntimeError('synthetic export/data preservation check failed')
        with tarfile.open(fileobj=io.BytesIO(body), mode='r:gz') as tar:
            member = tar.getmember('saturn.db')
            assert member.isfile() and member.size < 1024**3
            with tar.extractfile(member) as source, (root / 'returned.db').open('wb') as target:
                shutil.copyfileobj(source, target)
        db = sqlite3.connect('file:' + str(root / 'returned.db') + '?mode=ro', uri=True)
        report['after'] = fingerprint(db)
        assert report['after'] == before, 'synthetic rows changed'
        report['integrity_check'] = db.execute('PRAGMA integrity_check').fetchone()[0]
        report['migration25_recorded'] = bool(db.execute('SELECT 1 FROM schema_migrations WHERE id=25').fetchone())
        report['history_seq_index'] = bool(db.execute("SELECT 1 FROM sqlite_master WHERE name='idx_agent_history_seq' AND type='index'").fetchone())
        db.close()
        assert report['integrity_check'] == 'ok'
        assert report['migration25_recorded'] and report['history_seq_index'], 'migration25 not applied'
        assert report['graph_nodes'] == 32 and report['graph_edges'] == 1024
        # 0.2.32 may predate migration25; report this rather than claiming an upgrade proof.
        report['status'] = 'populated-graph-and-preservation-pass; inspect runtime-only syscall evidence'
    except Exception as error:
        report['status'] = 'diagnostic-failed'
        report['error'] = redact(str(error))
    finally:
        cleanup_started = True
        if attempted_up:
            try:
                logs = run('logs', '--lines', '10000', timeout=LOG_TIMEOUT)
                raw_log = logs.stdout + '\n' + logs.stderr
                (evidence / 'guest.log').write_text(redact(raw_log))
                if args.upload_path == 'guest':
                    report['guest_import_final_snapshot'] = protocol_records(raw_log, manifest, complete=False)
                report.update(runtime_evidence(raw_log))
            except Exception as error:
                report['log_capture_error'] = redact(str(error))
            try:
                report['disposable_down_exit'] = run('down', timeout=60).returncode
            except Exception as error:
                report['stop_error'] = redact(str(error))
        try:
            verify_launcher_pins(launcher)
            report['launcher_pins_unchanged'] = True
        except Exception:
            report['launcher_pins_unchanged'] = False
            report['status'], report['error'] = 'diagnostic-failed', 'launcher-pin-mismatch'
        if stopped:
            report['status'], report['error'] = 'diagnostic-failed', 'operator-stop'
        if report['status'] != 'diagnostic-failed':
            try:
                cache = root / 'cache/saturn-selfhost/rootfs'
                seal = cache.parent / 'rootfs-seal.json'
                assert json.loads(seal.read_text()) == source_fingerprint(cache), 'staged source changed after boot'
                assert report.get('disposable_down_exit') == 0, 'disposable cleanup failed'
                assert not report.get('log_capture_error'), 'runtime evidence unavailable'
                assert report.get('runtime_temp_writes'), 'no actual Rust SQLite spill writes observed'
                assert all(row['path'].startswith('/data/state/sqlite-tmp/etilqs_') and row['bytes'] > 0
                           for row in report['runtime_temp_writes']), 'spill escaped private disk temp'
                assert not report['runtime_trace_errors'], 'runtime syscall trace failed'
                assert not report['runtime_temp_open_failures'] and not report['runtime_temp_write_failures'], 'temp operation failed'
                assert any(row['target'] == '/data' and row['filesystem'] == 'ext4'
                           for row in report['mount_records']), 'guest spill volume is not ext4'
                assert report['private_temp_ready'] and all(row.get('mode') == '0o40700' and row.get('uid') == 0
                           and row.get('actual_create_write_fsync') == 'ok' for row in report['private_temp_ready']), 'private temp probe failed'
                report['status'] = 'PASS: runtime disk spill, migration25, graph, preserved history and cleanup'
            except (AssertionError, KeyError) as error:
                report['status'], report['error'] = 'diagnostic-failed', str(error)
        report['host_free_after_run_bytes'] = shutil.disk_usage('/tmp').free
        report['disposable_allocated_bytes'] = sum(os.lstat(Path(directory) / name).st_blocks * 512
            for directory, _, files in os.walk(root, followlinks=False) for name in files)
        (evidence / 'report.json').write_text(json.dumps(report, indent=2) + '\n')
        output = root / 'evidence.tar.gz'
        with tarfile.open(output, 'w:gz') as tar:
            for file in sorted(evidence.iterdir()):
                tar.add(file, arcname=file.name)
        output_dir = os.environ.get('SQLITE_VM_EVIDENCE_DIR')
        if output_dir:
            shutil.copytree(evidence, output_dir, dirs_exist_ok=True)
        print(f"STATUS={report['status']}")
        print(f'EVIDENCE={output}')
        print('Return ONLY evidence.tar.gz, not diagnostic data/cache/home/secret files.')
        print(f'Disposable files retained at {root}; no nuke/deletion performed.')
        for signum, handler in previous_handlers.items():
            signal.signal(signum, handler)
    if report['status'] == 'diagnostic-failed':
        sys.exit(1)


if __name__ == '__main__':
    main()
