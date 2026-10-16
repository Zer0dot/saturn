#!/usr/bin/env python3
"""Exact-head managed-KVM disk-spill regression; synthetic state only.

Stages candidate entrypoint/helper into a fresh pinned official image source.
The Rust runtime bytes stay unchanged. CI requires successful migration25,
real graph, preserved history, private ext4 spill writes and isolated shutdown.
"""
import argparse
import hashlib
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

HERE = Path(__file__).resolve().parent / 'sqlite_temp'
REPO = Path(__file__).resolve().parents[2]
MIGRATIONS = REPO / 'saturn/migrations'
SOURCE = 'aa680879fb812bc39e1ecd6e0b06715c34bc27b9'
BUNDLE_VERSION = 'sqlite-temp-vm-1'
ROWS = 373664
GIB = 1024**3
DATA_SIZE_GIB = 8
HOST_FREE_GIB = 16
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
    files = [Path(__file__).resolve(), REPO / 'docker/entrypoint.sh', REPO / 'docker/sqlite-temp.py',
             *HERE.glob('*.py'), *MIGRATIONS.glob('*.sql')]
    result = {}
    for path in sorted(files):
        assert path.is_file() and not path.is_symlink(), 'regression inputs must be ordinary files'
        result[str(path.relative_to(REPO))] = hashlib.sha256(path.read_bytes()).hexdigest()
    return result


def redact(text):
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


def instrument_disposable(root):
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
    for source, target in [(REPO / 'docker/entrypoint.sh', cache / 'usr/local/bin/entrypoint.sh'),
                           (REPO / 'docker/sqlite-temp.py', cache / 'usr/local/bin/sqlite-temp.py')]:
        assert not target.is_symlink() and root in target.parent.resolve().parents
        shutil.copyfile(source, target)
        os.chmod(target, 0o755 if source.name.endswith('.sh') else 0o644)
        staged[str(source.relative_to(REPO))] = hashlib.sha256(target.read_bytes()).hexdigest()
    diagnostic = cache / 'app/diag338'
    assert not diagnostic.exists() and root in diagnostic.parent.resolve().parents
    diagnostic.mkdir(mode=0o755)
    for name in ('trace_core.py', 'core_workload.py'):
        shutil.copyfile(HERE / name, diagnostic / name)
        os.chmod(diagnostic / name, 0o644)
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
            'core_helper_sha256': hashlib.sha256((diagnostic / 'core_workload.py').read_bytes()).hexdigest(),
            'modified_files': ['usr/local/bin/saturn (wrapper; original renamed, bytes unchanged)',
                               'app/diag338/trace_core.py', 'app/diag338/core_workload.py',
                               'rootfs-seal.json (only when present)']}


def self_test():
    with tempfile.TemporaryDirectory(prefix='s338-selftest-') as temp:
        root = Path(temp)
        _, before = make_fixture(root, 4096)
        db = sqlite3.connect(root / 'synthetic.db')
        db.executescript((MIGRATIONS / '025_history_order.sql').read_text())
        assert fingerprint(db) == before
        assert len(list(db.execute('SELECT sender_id,to_agent,COUNT(*) FROM messages GROUP BY sender_kind,sender_id,to_agent'))) == 1024
        db.close()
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--self-test', action='store_true')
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
    root = Path(tempfile.mkdtemp(prefix='s338-', dir='/tmp')).resolve()
    os.chmod(root, 0o700)
    for directory in ('home', 'config', 'cache', 'run', 'tmp', 'data', 'evidence'):
        (root / directory).mkdir(mode=0o700)
    evidence = root / 'evidence'
    report = {'bundle_source': SOURCE, 'bundle_version': BUNDLE_VERSION,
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
           'SATURN_IMAGE': args.image, 'SATURN_BIND': '127.0.0.1', 'SATURN_NO_OPEN': '1',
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

    def run(*command, timeout=600):
        try:
            result = subprocess.run([str(launcher), *command], env=env, capture_output=True,
                                    text=True, timeout=timeout)
        except subprocess.TimeoutExpired as error:
            def text(value):
                return value.decode(errors='replace') if isinstance(value, bytes) else value or ''
            with (evidence / 'launcher.log').open('a') as output:
                output.write(redact(text(error.stdout) + '\n' + text(error.stderr)) + '\n')
            raise
        with (evidence / 'launcher.log').open('a') as output:
            output.write(redact(result.stdout + '\n' + result.stderr) + '\n')
        return result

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
        if not cleanup_started:
            raise RuntimeError('received ' + signal.Signals(signum).name)

    try:
        for signum in (signal.SIGTERM, signal.SIGINT):
            previous_handlers[signum] = signal.signal(signum, interrupted)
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
        attempted_up = True
        boot = run('up', '--no-open', '--no-codex-oauth')
        report['empty_boot_exit'] = boot.returncode
        report['host_free_after_image_pull_bytes'] = shutil.disk_usage('/tmp').free
        if boot.returncode:
            raise RuntimeError('isolated empty VM failed; see sanitized launcher.log')
        report['runtime_version_report'] = redact(run('--version', timeout=30).stdout.strip())
        assert run('down', timeout=60).returncode == 0, 'disposable VM did not stop before instrumentation'
        report['instrumentation'] = instrument_disposable(root)
        print('Rebooting disposable image with core syscall tracer; original runtime binary unchanged.', flush=True)
        report['diagnostic_boot_exit'] = run('up', '--no-open', '--no-codex-oauth').returncode
        if report['diagnostic_boot_exit']:
            raise RuntimeError('instrumented disposable VM failed; collect core syscall evidence')
        client = Client(f'http://127.0.0.1:{port}')
        status, _, body = client.request('POST', '/api/v1/login', {'display_name': 'Diagnostic empty'})
        report['login_status'] = status
        if status != 200:
            raise RuntimeError('disposable login failed')
        # Operator capability is read ONLY from freshly-created, guarded diagnostic secrets.
        token = operator_token(root, optional=True)
        if token:
            report['operator_status'] = client.request('POST', '/api/v1/operator/session', {'token': token})[0]
        boundary = 's338-' + uuid.uuid4().hex
        data = archive.read_bytes()
        multipart = (f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="synthetic.tar.gz"\r\nContent-Type: application/gzip\r\n\r\n'.encode()
                     + data + f'\r\n--{boundary}--\r\n'.encode())
        import http.client
        connection = http.client.HTTPConnection('127.0.0.1', port, timeout=180)
        connection.request('POST', '/api/v1/canvas/import', multipart,
                           {'Host': client.host, 'Origin': client.origin, 'Sec-Fetch-Site': 'same-origin',
                            'Cookie': '; '.join(f'{k}={v}' for k, v in client.cookies.items()),
                            'Content-Type': f'multipart/form-data; boundary={boundary}'})
        response = connection.getresponse()
        report['import_status'] = response.status
        report['import_body'] = redact(response.read(16384).decode(errors='replace'))
        connection.close()
        if report['import_status'] != 200:
            raise RuntimeError('synthetic import rejected')
        time.sleep(3)
        # Identity rows were intentionally replaced by the synthetic import; log in anew.
        client.cookies = {k: v for k, v in client.cookies.items() if k == 'saturn_operator'}
        deadline = time.monotonic() + 150
        while True:
            try:
                status, _, _ = client.request('POST', '/api/v1/login', {'display_name': 'SQLite synthetic diagnostic', 'existing': True})
                if status == 200:
                    break
            except (OSError, http.client.HTTPException):
                pass
            if time.monotonic() >= deadline:
                raise RuntimeError('runtime did not recover after synthetic migration25 import')
            time.sleep(2)
        status, _, body = client.request('GET', '/api/v1/graph')
        report['graph_status'] = status
        if status != 200:
            report['graph_body'] = redact(body.decode(errors='replace')[:16384])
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
                logs = run('logs', '--lines', '10000', timeout=30)
                raw_log = logs.stdout + '\n' + logs.stderr
                (evidence / 'guest.log').write_text(redact(raw_log))
                report.update(runtime_evidence(raw_log))
            except Exception as error:
                report['log_capture_error'] = redact(str(error))
            try:
                report['disposable_down_exit'] = run('down', timeout=60).returncode
            except Exception as error:
                report['stop_error'] = redact(str(error))
        if report['status'] != 'diagnostic-failed':
            try:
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
