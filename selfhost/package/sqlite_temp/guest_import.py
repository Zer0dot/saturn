#!/usr/bin/env python3
"""One full import through guest Caddy; credentials and response bodies stay private."""
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import stat
import time

from stack_client import Client

ROOT = Path('/app/diag338')
FIELDS = {'run_id', 'origin', 'boundary', 'archive_bytes', 'archive_sha256', 'body_bytes', 'body_sha256'}
RESULT_FIELDS = {'run_id', 'status', 'reason', 'archive_sha256', 'body_sha256',
                 'without_operator', 'invalid_operator', 'foreign_origin', 'operator_status',
                 'import_status', 'relogin_status'}
REASONS = {'ok', 'manifest', 'duplicate', 'stopped', 'timeout', 'policy', 'request', 'protocol'}


CLIENT_PHASES = ('main', 'manifest-loaded', 'once-claimed', 'archive-loaded', 'login-ready',
                 'policy-passed', 'import-begin', 'import-response', 'recovery-ready')
OWNER_PHASES = ('pre-client-spawn', 'post-client-spawn', 'client-spawn-failed', 'poll-entered', 'cleanup-begin',
                'client-close-begin', 'client-waited', 'client-close-failed',
                'entry-close-begin', 'entry-waited', 'entry-close-failed')


def valid_phase(value, manifest, phases):
    assert set(value) == {'run_id', 'phase', 'elapsed_ms'}
    assert value['run_id'] == manifest['run_id'] and value['phase'] in phases
    assert type(value['elapsed_ms']) is int and 0 <= value['elapsed_ms'] <= 1200000
    return value


class ClientCapture:
    """Strict finite private-pipe records; never forward arbitrary child output."""
    def __init__(self, manifest, forward):
        self.manifest, self.forward = manifest, forward
        self.offset, self.phases, self.result = 0, [], None

    def read(self, output, *, final=False):
        assert len(output) <= 8192
        while b'\n' in output[self.offset:]:
            end = output.index(b'\n', self.offset)
            assert end - self.offset <= 4096
            value = json.loads(output[self.offset:end])
            self.offset = end + 1
            assert isinstance(value, dict)
            if 'phase' in value:
                valid_phase(value, self.manifest, CLIENT_PHASES)
                assert self.result is None and len(self.phases) < len(CLIENT_PHASES)
                assert value['phase'] == CLIENT_PHASES[len(self.phases)]
                assert not self.phases or value['elapsed_ms'] >= self.phases[-1]['elapsed_ms']
                self.phases.append(value)
                self.forward(value)
            else:
                assert self.result is None
                self.result = valid_result(value, self.manifest)
                if self.result['status'] == 'pass':
                    assert len(self.phases) == len(CLIENT_PHASES)
        if final:
            assert self.offset == len(output) and self.result is not None
        return self.result


def read_regular(path, limit, uid=0):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    with os.fdopen(fd, 'rb') as stream:
        info = os.fstat(stream.fileno())
        assert stat.S_ISREG(info.st_mode) and info.st_uid == uid and info.st_nlink == 1
        assert not info.st_mode & 0o222 and info.st_size <= limit
        value = stream.read(limit + 1)
        assert len(value) == info.st_size and len(value) <= limit
        return value


def multipart(archive, boundary):
    return (f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="synthetic.tar.gz"\r\nContent-Type: application/gzip\r\n\r\n'.encode()
            + archive + f'\r\n--{boundary}--\r\n'.encode())


def load_manifest(root=ROOT, uid=0):
    value = json.loads(read_regular(root / 'import.json', 4096, uid))
    assert set(value) == FIELDS and re.fullmatch('[a-f0-9]{32}', value['run_id'])
    assert value['boundary'] == 's338-' + value['run_id']
    Client(value['origin'])
    for name in ('archive_bytes', 'body_bytes'):
        assert type(value[name]) is int and 0 < value[name] < 32 * 1024 * 1024
    for name in ('archive_sha256', 'body_sha256'):
        assert re.fullmatch('[a-f0-9]{64}', value[name])
    return value


def claim_once(run_id, directory=Path('/data/state/sqlite-gate'), uid=0):
    directory.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    directory.mkdir(mode=0o700, exist_ok=True)
    fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        info = os.fstat(fd)
        assert info.st_uid == uid and stat.S_IMODE(info.st_mode) == 0o700
        marker = os.open(run_id, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
                         0o600, dir_fd=fd)
        os.close(marker)
    finally:
        os.close(fd)


def valid_result(value, manifest):
    assert isinstance(value, dict) and set(value) == RESULT_FIELDS
    assert value['run_id'] == manifest['run_id'] and value['status'] in ('pass', 'fail')
    assert value['reason'] in REASONS
    for key in ('archive_sha256', 'body_sha256'):
        assert value[key] == manifest[key]
    for key in RESULT_FIELDS - {'run_id', 'status', 'reason', 'archive_sha256', 'body_sha256'}:
        assert type(value[key]) is int and 0 <= value[key] <= 599
    if value['status'] == 'pass':
        assert value['reason'] == 'ok'
        assert all(value[key] == 403 for key in ('without_operator', 'invalid_operator', 'foreign_origin'))
        assert value['operator_status'] == 204
        assert all(value[key] == 200 for key in ('import_status', 'relogin_status'))
    return value


def exercise(manifest, archive, token, *, port=8080, stopped=lambda: False, total=480, on_client=lambda _: None, phase=lambda _: None):
    deadline = time.monotonic() + total
    result = {key: 0 for key in RESULT_FIELDS}
    result.update(run_id=manifest['run_id'], status='fail', reason='request',
                  archive_sha256=manifest['archive_sha256'], body_sha256=manifest['body_sha256'])
    client = Client(manifest['origin'], connect_port=port, deadline=deadline, stopped=stopped)
    on_client(client)
    def check():
        if stopped():
            raise InterruptedError()
        if time.monotonic() >= deadline:
            raise TimeoutError()
    def login(until, payload):
        client.deadline = min(until, deadline)
        while True:
            check()
            try:
                if client.request('POST', '/api/v1/login', payload)[0] == 200:
                    return
            except (OSError, http.client.HTTPException):
                pass
            if time.monotonic() >= min(until, deadline):
                raise TimeoutError()
            time.sleep(min(.2, max(0, deadline - time.monotonic())))
    try:
        check()
        data = multipart(archive, manifest['boundary'])
        assert len(archive) == manifest['archive_bytes'] and hashlib.sha256(archive).hexdigest() == manifest['archive_sha256']
        assert len(data) == manifest['body_bytes'] and hashlib.sha256(data).hexdigest() == manifest['body_sha256']
        assert isinstance(token, str) and re.fullmatch('[a-fA-F0-9]{32,}', token)
        login(time.monotonic() + 150, {'display_name': 'Diagnostic empty'})
        phase('login-ready')
        client.deadline = deadline
        check()
        result['without_operator'] = client.request('POST', '/api/v1/canvas/import')[0]
        check()
        result['invalid_operator'] = client.request('POST', '/api/v1/operator/session', {'token': '0' * 64})[0]
        check()
        assert result['without_operator'] == 403 and result['invalid_operator'] == 403
        result['operator_status'] = client.request('POST', '/api/v1/operator/session', {'token': token})[0]
        token = None
        check()
        result['foreign_origin'] = client.request('POST', '/api/v1/canvas/import', origin_header='http://foreign.invalid')[0]
        assert all(result[key] == 403 for key in ('without_operator', 'invalid_operator', 'foreign_origin'))
        assert result['operator_status'] == 204
        phase('policy-passed')
        check()
        phase('import-begin')
        status, _, response = client.request_bytes('POST', '/api/v1/canvas/import', data,
            extra_headers={'Content-Type': 'multipart/form-data; boundary=' + manifest['boundary']})
        phase('import-response')
        result['import_status'] = status
        assert len(response) <= 16384 and status == 200
        check()
        recovery = min(deadline, time.monotonic() + 150)
        time.sleep(min(3, max(0, deadline - time.monotonic())))
        client.cookies = {k: v for k, v in client.cookies.items() if k == 'saturn_operator'}
        login(recovery, {'display_name': 'SQLite synthetic diagnostic', 'existing': True})
        phase('recovery-ready')
        result.update(relogin_status=200, status='pass', reason='ok')
    except InterruptedError:
        result['reason'] = 'stopped'
    except TimeoutError:
        result['reason'] = 'timeout'
    except AssertionError:
        result['reason'] = 'policy' if result['operator_status'] else 'manifest'
    except (OSError, http.client.HTTPException, ValueError):
        result['reason'] = 'request'
    return valid_result(result, manifest)


def main(*, root=ROOT, once=None, port=8080, total=480, uid=0):
    import signal
    stop = False
    active = []
    def interrupt(_sig, _frame):
        nonlocal stop
        stop = True
        for connection in active:
            connection.interrupt()
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, interrupt)
    run_id = os.environ.pop('SQLITE_GATE_RUN_ID')
    assert re.fullmatch('[a-f0-9]{32}', run_id)
    started = time.monotonic()
    def phase(name):
        print(json.dumps({'run_id': run_id, 'phase': name,
                          'elapsed_ms': int((time.monotonic() - started) * 1000)}, separators=(',', ':')), flush=True)
    phase('main')
    manifest = load_manifest(root, uid)
    assert manifest['run_id'] == run_id
    phase('manifest-loaded')
    claim_once(run_id, uid=uid, **({} if once is None else {'directory': once}))
    phase('once-claimed')
    archive = read_regular(root / 'synthetic-import.tar.gz', 32 * 1024 * 1024, uid)
    phase('archive-loaded')
    result = exercise(manifest, archive, os.environ.pop('SATURN_SELFHOST__OPERATOR_TOKEN', None),
                      stopped=lambda: stop, on_client=active.append, phase=phase, port=port, total=total)
    print(json.dumps(result, separators=(',', ':')), flush=True)
    return 0 if result['status'] == 'pass' else 1


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except Exception:
        raise SystemExit(1)


def protocol_records(raw_log, manifest, *, complete=True):
    records = {kind: [] for kind in ('START', 'RESULT', 'REAP', 'OWNER', 'CLIENT', 'PROGRESS')}
    for line in raw_log.splitlines():
        if not line.startswith('SQLITE_GATE_'):
            continue
        assert len(line) <= 8192
        prefix, payload = line.split(' ', 1)
        kind = prefix.removeprefix('SQLITE_GATE_')
        assert kind in records
        value = json.loads(payload)
        assert isinstance(value, dict) and value.get('run_id') == manifest['run_id']
        records[kind].append(value)
        assert len(records[kind]) <= {'OWNER': len(OWNER_PHASES), 'CLIENT': len(CLIENT_PHASES), 'PROGRESS': 34}.get(kind, 1)
        if kind in ('OWNER', 'CLIENT'):
            valid_phase(value, manifest, OWNER_PHASES if kind == 'OWNER' else CLIENT_PHASES)
            previous = records[kind][:-1]
            assert not previous or value['elapsed_ms'] >= previous[-1]['elapsed_ms']
            assert value['phase'] not in [row['phase'] for row in previous]
            if kind == 'CLIENT':
                assert value['phase'] == CLIENT_PHASES[len(previous)]
            else:
                prerequisites = {'post-client-spawn': 'pre-client-spawn', 'client-spawn-failed': 'pre-client-spawn',
                    'poll-entered': 'post-client-spawn', 'client-close-begin': 'post-client-spawn',
                    'client-waited': 'client-close-begin', 'client-close-failed': 'client-close-begin',
                    'entry-close-begin': 'cleanup-begin', 'entry-waited': 'entry-close-begin',
                    'entry-close-failed': 'entry-close-begin'}
                if value['phase'] in prerequisites:
                    assert prerequisites[value['phase']] in [row['phase'] for row in previous]
        elif kind == 'PROGRESS':
            assert set(value) == {'run_id', 'ordinal', 'elapsed_ms'}
            assert type(value['ordinal']) is int and value['ordinal'] == len(records[kind])
            assert type(value['elapsed_ms']) is int and 0 <= value['elapsed_ms'] <= 1200000
            assert len(records[kind]) == 1 or value['elapsed_ms'] >= records[kind][-2]['elapsed_ms']
        elif kind == 'START':
            assert set(value) == {'run_id'}
        elif kind == 'RESULT':
            valid_result(value, manifest)
        else:
            assert set(value) == {'run_id', 'reaped', 'exit'}
            assert value['reaped'] is True and type(value['exit']) is int
    if complete:
        assert all(len(records[kind]) == 1 for kind in ('START', 'RESULT', 'REAP'))
        assert [row['phase'] for row in records['CLIENT']] == list(CLIENT_PHASES)
        assert all(name in [row['phase'] for row in records['OWNER']] for name in ('pre-client-spawn', 'post-client-spawn', 'poll-entered', 'client-waited'))
        assert not any(row['phase'].endswith('-failed') for row in records['OWNER'])
        assert records['RESULT'][0]['status'] == 'pass' and records['REAP'][0]['exit'] == 0
        positions = [raw_log.index('SQLITE_GATE_' + kind + ' ') for kind in ('START', 'RESULT', 'REAP')]
        assert positions == sorted(positions)
    return records
