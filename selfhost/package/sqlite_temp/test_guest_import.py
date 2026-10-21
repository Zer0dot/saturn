#!/usr/bin/env python3
"""Actual owned HTTP/process tests; local controls are not guest acceptance."""
from contextlib import redirect_stdout
import ctypes
import hashlib
from http.server import BaseHTTPRequestHandler, HTTPServer
import importlib.util
import io
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

import guest_import as client
import guest_supervisor as owner
import stack_client as wire


def manifest(archive=b'synthetic'):
    run_id = 'a' * 32
    body = client.multipart(archive, 's338-' + run_id)
    return dict(run_id=run_id, boundary='s338-' + run_id, origin='http://127.0.0.1:49321',
                archive_bytes=len(archive), archive_sha256=hashlib.sha256(archive).hexdigest(),
                body_bytes=len(body), body_sha256=hashlib.sha256(body).hexdigest())


def result(m, passed=True):
    return dict(run_id=m['run_id'], status='pass' if passed else 'fail', reason='ok' if passed else 'request',
        archive_sha256=m['archive_sha256'], body_sha256=m['body_sha256'], without_operator=403,
        invalid_operator=403, foreign_origin=403, operator_status=204, import_status=200, relogin_status=200)


class Protocol(unittest.TestCase):
    def test_ordinary_immutable_manifest_and_duplicate_marker_fail_closed(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            value = manifest()
            (root / 'import.json').write_text(json.dumps(value))
            (root / 'import.json').chmod(0o444)
            self.assertEqual(client.load_manifest(root, os.getuid()), value)
            client.claim_once(value['run_id'], root / 'once', os.getuid())
            with self.assertRaises(FileExistsError):
                client.claim_once(value['run_id'], root / 'once', os.getuid())
            (root / 'import.json').unlink()
            (root / 'import.json').symlink_to(root / 'once')
            with self.assertRaises(OSError):
                client.load_manifest(root, os.getuid())

    def test_operator_contract_requires_exact_pinned_no_content(self):
        value = result(manifest())
        self.assertEqual(client.valid_result(value, manifest())['operator_status'], 204)
        for wrong in (200, 201, 202, 403):
            with self.assertRaises(AssertionError):
                client.valid_result({**value, 'operator_status': wrong}, manifest())

    def test_missing_stale_duplicate_oversize_and_failed_evidence_rejected(self):
        m = manifest()
        rows = [('START', {'run_id': m['run_id']}), ('RESULT', result(m)),
                ('REAP', {'run_id': m['run_id'], 'reaped': True, 'exit': 0})]
        def log(values):
            return '\n'.join('SQLITE_GATE_' + kind + ' ' + json.dumps(value) for kind, value in values)
        observations = [('OWNER', {'run_id': m['run_id'], 'phase': phase, 'elapsed_ms': i}) for i, phase in enumerate(('pre-client-spawn', 'post-client-spawn', 'poll-entered', 'client-close-begin', 'client-waited'))]
        observations += [('CLIENT', {'run_id': m['run_id'], 'phase': phase, 'elapsed_ms': i}) for i, phase in enumerate(client.CLIENT_PHASES)]
        complete = [rows[0], *observations, *rows[1:]]
        self.assertEqual(len(client.protocol_records(log(complete), m)), 6)
        bad = [rows[:2], rows + rows[:1], list(reversed(rows)),
               [('START', {'run_id': 'b' * 32}), *rows[1:]],
               [rows[0], ('RESULT', result(m, False)), rows[2]],
               [rows[0], ('RESULT', {**result(m), 'secret': 'x'}), rows[2]],
               [rows[0], ('RESULT', {**result(m), 'reason': 'x' * 9000}), rows[2]],
               [rows[0], rows[1], ('REAP', {'run_id': m['run_id'], 'reaped': 1, 'exit': 0})]]
        for values in bad:
            with self.assertRaises((AssertionError, ValueError)):
                client.protocol_records(log(values), m)

    def test_finite_private_phase_capture_and_owner_progress_reject_bad_output(self):
        m = manifest()
        phase = {'run_id': m['run_id'], 'phase': 'main', 'elapsed_ms': 0}
        canary = 'PRIVATE-CANARY'
        bad = [json.dumps({**phase, 'secret': canary}).encode() + b'\n',
               json.dumps({**phase, 'phase': 'import-begin'}).encode() + b'\n',
               json.dumps({**phase, 'run_id': 'b' * 32}).encode() + b'\n',
               json.dumps({**phase, 'elapsed_ms': True}).encode() + b'\n',
               (json.dumps(phase) + '\n' + json.dumps(phase) + '\n').encode(),
               b'x' * 8193, b'x' * 4097 + b'\n']
        for raw in bad:
            forwarded = []
            with self.assertRaises((AssertionError, ValueError)):
                client.ClientCapture(m, forwarded.append).read(raw, final=True)
            self.assertNotIn(canary, json.dumps(forwarded))
        base = 'SQLITE_GATE_START ' + json.dumps({'run_id': m['run_id']}) + '\n'
        progress = lambda n: 'SQLITE_GATE_PROGRESS ' + json.dumps({'run_id': m['run_id'], 'ordinal': n, 'elapsed_ms': n * 15000}) + '\n'
        self.assertEqual(len(client.protocol_records(base + ''.join(progress(n) for n in range(1, 35)), m, complete=False)['PROGRESS']), 34)
        for raw in (base + ''.join(progress(n) for n in range(1, 36)), base + progress(2),
                    base + 'SQLITE_GATE_OWNER ' + json.dumps({**phase, 'phase': 'client-waited'})):
            with self.assertRaises(AssertionError):
                client.protocol_records(raw, m, complete=False)


class ActualHTTP(unittest.TestCase):
    def tearDown(self):
        self.assertFalse(any(row.name == 'sqlite-http-deadline' for row in threading.enumerate()))

    def exercise(self, *, bad_policy=False, ambiguous=False, archive=None):
        archive = archive or b'synthetic' * 50000
        m = manifest(archive)
        seen = []
        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass
            def do_POST(self):
                data = self.rfile.read(int(self.headers.get('Content-Length', 0)))
                seen.append((self.path, data, dict(self.headers)))
                status = 200
                cookie = None
                if self.path.endswith('/login'):
                    cookie = 'saturn_user=synthetic; Path=/; HttpOnly'
                elif self.path.endswith('/operator/session'):
                    status = 403 if json.loads(data)['token'] == '0' * 64 else 204
                    if status == 204:
                        cookie = 'saturn_operator=synthetic-operator; Path=/; HttpOnly'
                elif self.path.endswith('/import'):
                    if not data:
                        status = 200 if bad_policy else 403
                    else:
                        assert hashlib.sha256(data).hexdigest() == m['body_sha256']
                        if ambiguous:
                            self.close_connection = True
                            return
                self.send_response(status)
                if cookie:
                    self.send_header('Set-Cookie', cookie)
                self.send_header('Content-Length', '2')
                self.end_headers()
                self.wfile.write(b'{}')
        server = HTTPServer(('127.0.0.1', 0), Handler)
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            # Shorten only local success recovery sleep, never production deadlines.
            sleep = time.sleep
            with patch.object(client.time, 'sleep', side_effect=lambda delay: sleep(min(delay, .01))):
                output = client.exercise(m, archive, 'f' * 64, port=server.server_port, total=10)
        finally:
            server.shutdown(); thread.join(2); server.server_close()
        self.assertFalse(thread.is_alive())
        self.assertNotIn('f' * 64, json.dumps(output))
        for _, _, headers in seen:
            self.assertEqual(headers['Host'], '127.0.0.1:49321')
        imports = [row for row in seen if row[0].endswith('/import') and row[1]]
        self.assertEqual(len(imports), 0 if bad_policy else 1)
        if not bad_policy:
            self.assertEqual(imports[0][2]['Origin'], m['origin'])
            self.assertIn('saturn_operator=', imports[0][2]['Cookie'])
        return output

    def test_actual_auth_origin_full_body_once_and_restart_login(self):
        self.assertEqual(self.exercise()['status'], 'pass')

    def test_policy_failure_and_ambiguous_response_never_retry_import(self):
        self.assertEqual(self.exercise(bad_policy=True)['status'], 'fail')
        self.assertEqual(self.exercise(ambiguous=True)['status'], 'fail')

    def test_exact_full_size_multipart_wire_hash(self):
        self.assertEqual(self.exercise(archive=b'x' * 23954907)['status'], 'pass')

    def test_real_stop_during_socket_setup_and_after_close_has_no_connect(self):
        stopped = False
        owned = []
        connection = client.Client('http://127.0.0.1:49321', stopped=lambda: stopped)
        original = socket.socket
        def interrupt(_sig, _frame):
            nonlocal stopped
            stopped = True
            connection.interrupt()
        def create(*args, **kwargs):
            value = original(*args, **kwargs); owned.append(value)
            os.kill(os.getpid(), signal.SIGTERM)
            os.kill(os.getpid(), signal.SIGINT)
            return value
        previous = {sig: signal.signal(sig, interrupt) for sig in (signal.SIGTERM, signal.SIGINT)}
        try:
            with patch.object(wire.socket, 'socket', side_effect=create):
                with self.assertRaises(InterruptedError):
                    connection.request('GET', '/graph')
            self.assertEqual(len(owned), 1)
            self.assertEqual(owned[0].fileno(), -1)
            self.assertIsNone(connection._active)
            os.kill(os.getpid(), signal.SIGTERM)
            os.kill(os.getpid(), signal.SIGINT)
            with self.assertRaises(InterruptedError):
                connection.request('GET', '/export')
        finally:
            for sig, handler in previous.items(): signal.signal(sig, handler)
            for value in owned: value.close()

    def test_actual_native_and_candidate_tcp_nodelay_match(self):
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0)); listener.listen(2)
            port = listener.getsockname()[1]
            native = wire.http.client.HTTPConnection('127.0.0.1', port, timeout=.5)
            candidate = wire.LoopbackConnection(port, .5, lambda: False)
            try:
                native.connect(); candidate.connect()
                self.assertEqual(native.sock.getsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY), 1)
                self.assertEqual(candidate.owned_socket.getsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY), 1)
            finally:
                native.close(); candidate.close()
                if candidate.owned_socket is not None: candidate.owned_socket.close()

    def test_response_close_fault_still_closes_owned_socket_and_joins_watcher(self):
        class Okay(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass
            def do_GET(self):
                self.send_response(200); self.send_header('Content-Length', '2'); self.end_headers()
                self.wfile.write(b'{}')
        server = HTTPServer(('127.0.0.1', 0), Okay)
        thread = threading.Thread(target=server.serve_forever); thread.start()
        created, factory = [], wire.LoopbackConnection
        original = wire.http.client.HTTPResponse.close
        def create(*args, **kwargs):
            value = factory(*args, **kwargs); created.append(value); return value
        def bad_close(response):
            original(response)
            raise OSError('injected-close')
        connection = client.Client('http://127.0.0.1:49321', connect_port=server.server_port)
        try:
            with patch.object(wire, 'LoopbackConnection', side_effect=create), \
                    patch.object(wire.http.client.HTTPResponse, 'close', bad_close):
                with self.assertRaises(OSError): connection.request('GET', '/graph')
            self.assertIsNone(connection._active)
            self.assertEqual(created[0].owned_socket.fileno(), -1)
        finally:
            server.shutdown(); thread.join(2); server.server_close()

    def test_watcher_start_failure_has_no_http_or_unowned_socket(self):
        connection = client.Client('http://127.0.0.1:49321')
        created, original = [], wire.LoopbackConnection
        def create(*args, **kwargs):
            owned = original(*args, **kwargs); created.append(owned); return owned
        with patch.object(wire, 'LoopbackConnection', side_effect=create), \
                patch.object(wire.threading.Thread, 'start', side_effect=RuntimeError('injected')):
            with self.assertRaises(RuntimeError):
                connection.request('GET', '/graph')
        self.assertEqual(len(created), 1)
        self.assertIsNone(created[0].owned_socket)
        self.assertIsNone(connection._active)

    def test_actual_trickle_response_respects_absolute_deadline(self):
        class Slow(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass
            def do_GET(self):
                self.send_response(200); self.send_header('Content-Length', '100'); self.end_headers()
                try:
                    for _ in range(20):
                        self.wfile.write(b'x'); self.wfile.flush(); time.sleep(.03)
                except (BrokenPipeError, ConnectionResetError):
                    pass
        server = HTTPServer(('127.0.0.1', 0), Slow)
        thread = threading.Thread(target=server.serve_forever); thread.start()
        started = time.monotonic()
        try:
            connection = client.Client('http://127.0.0.1:49321', connect_port=server.server_port,
                                       deadline=started + .15)
            with self.assertRaises(TimeoutError):
                connection.request('GET', '/graph')
            self.assertLess(time.monotonic() - started, .6)
        finally:
            server.shutdown(); thread.join(2); server.server_close()

    def test_real_signal_unblocks_native_full_body_sendall_without_followup(self):
        for signum in (signal.SIGTERM, signal.SIGINT):
            requests = []
            class NoRead(BaseHTTPRequestHandler):
                def log_message(self, *_args):
                    pass
                def do_POST(self):
                    requests.append(self.path)
                    time.sleep(.05)
                    os.kill(os.getpid(), signum)
                    time.sleep(.1)
                    self.close_connection = True
            server = HTTPServer(('127.0.0.1', 0), NoRead)
            thread = threading.Thread(target=server.serve_forever); thread.start()
            stopped = False
            connection = client.Client('http://127.0.0.1:49321', connect_port=server.server_port,
                                       stopped=lambda: stopped)
            def interrupt(_sig, _frame):
                nonlocal stopped
                stopped = True
                connection.interrupt()
            previous = signal.signal(signum, interrupt)
            started = time.monotonic()
            try:
                with self.assertRaises((OSError, client.http.client.HTTPException)):
                    connection.request_bytes('POST', '/import', b'x' * 23954907)
                self.assertTrue(stopped)
                with self.assertRaises(InterruptedError):
                    connection.request('GET', '/export')
                self.assertLess(time.monotonic() - started, 1)
                self.assertEqual(requests, ['/import'])
            finally:
                signal.signal(signum, previous)
                server.shutdown(); thread.join(2); server.server_close()

    def test_main_real_graph_signals_prevent_export_pass_and_still_down(self):
        for signum in (signal.SIGTERM, signal.SIGINT):
            target, requests = [], []
            class StopGraph(BaseHTTPRequestHandler):
                def log_message(self, *_args):
                    pass
                def do_POST(self):
                    self.rfile.read(int(self.headers.get('Content-Length', 0)))
                    requests.append(self.path)
                    status = 204 if self.path.endswith('/operator/session') else 200
                    self.send_response(status); self.send_header('Content-Length', '2'); self.end_headers()
                    self.wfile.write(b'{}')
                def do_GET(self):
                    requests.append(self.path)
                    self.send_response(200); self.send_header('Content-Length', '2'); self.end_headers()
                    until = time.monotonic() + 2
                    while not target and time.monotonic() < until:
                        time.sleep(.001)
                    os.kill(target[0], signum)
                    time.sleep(.3)
                    try:
                        self.wfile.write(b'{}')
                    except (BrokenPipeError, ConnectionResetError):
                        pass
            server = HTTPServer(('127.0.0.1', 0), StopGraph)
            thread = threading.Thread(target=server.serve_forever); thread.start()
            try:
                with tempfile.TemporaryDirectory() as folder:
                    root = Path(folder); disposable = root / 'state'; disposable.mkdir()
                    launcher, calls = root / 'launcher', root / 'calls'
                    launcher.write_text(f"""#!{sys.executable}
import os,signal,sys
with open({str(calls)!r},'a') as out: out.write(sys.argv[1]+'\\n')
if sys.argv[1]=='--launcher-version': print('saturn-selfhost 0.2.33')
if sys.argv[1]=='logs':
 print('canvas-import restart\\n{{"kind":"runtime-exec"}}\\n{{"kind":"runtime-exec"}}')
""")
                    launcher.chmod(0o755)
                    runner = root / 'runner.py'
                    gate_path = Path(__file__).parents[1] / 'verify-sqlite-temp.py'
                    runner.write_text(f"""import importlib.util,sys
from pathlib import Path
spec=importlib.util.spec_from_file_location('gate',{str(gate_path)!r})
gate=importlib.util.module_from_spec(spec);spec.loader.exec_module(gate)
gate.os.geteuid=lambda:1000
gate.tempfile.mkdtemp=lambda **kwargs:{str(disposable)!r}
gate.shutil.disk_usage=lambda path:type('Usage',(),{{'free':20*1024**3}})()
gate.verify_launcher_pins=lambda launcher:None
def fixture(root):
 path=root/'archive';path.write_bytes(b'synthetic');return path,{{}}
gate.make_fixture=fixture
gate.instrument_disposable=lambda *args:{{}}
gate.protocol_records=lambda raw,m,**kwargs:{{'START':[{{}}],'RESULT':[{{'import_status':200}}],'REAP':[{{}}], 'OWNER':[], 'CLIENT':[], 'PROGRESS':[]}}
gate.operator_token=lambda root:'f'*64
original=gate.Client
class LocalClient(original):
 def __init__(self,origin,**kwargs):super().__init__(origin,connect_port={server.server_port},**kwargs)
gate.Client=LocalClient
sys.argv=['gate','--launcher',{str(launcher)!r},'--image','test.invalid/image@sha256:'+64*'a']
gate.main()
""")
                    started = time.monotonic()
                    child = subprocess.Popen([sys.executable, str(runner)], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    target.append(child.pid)
                    try:
                        out, err = child.communicate(timeout=5)
                        self.assertEqual(child.returncode, 1, err)
                        self.assertLess(time.monotonic() - started, 2)
                        report = json.loads((disposable / 'evidence/report.json').read_text())
                        self.assertEqual(report['status'], 'diagnostic-failed')
                        self.assertEqual(report['termination_signal'], signal.Signals(signum).name)
                        self.assertEqual(report['disposable_down_exit'], 0)
                        self.assertIn('/api/v1/graph', requests)
                        self.assertNotIn('/api/v1/canvas/export', requests)
                        self.assertEqual(calls.read_text().splitlines()[-1], 'down')
                    finally:
                        if child.poll() is None: child.kill()
                        child.wait(timeout=1)
            finally:
                server.shutdown(); thread.join(2); server.server_close()


    def test_main_repeated_signals_and_log_fault_reap_commands_and_still_down(self):
        for signum in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=signum), tempfile.TemporaryDirectory() as folder:
                parent = Path(folder); root = parent / 'state'; root.mkdir(mode=0o700)
                launcher, calls = parent / 'launcher', parent / 'calls'
                launcher.write_text(f"""#!{sys.executable}
import os,signal,sys,time
with open({str(calls)!r},'a') as out: out.write(sys.argv[1]+'\\n')
if sys.argv[1]=='--launcher-version': print('saturn-selfhost 0.2.33')
if sys.argv[1]=='up':
 os.kill(os.getppid(),{int(signum)}); os.kill(os.getppid(),{int(signum)})
 time.sleep(5)
if sys.argv[1]=='logs': time.sleep(5)
""")
                launcher.chmod(0o755)
                runner = parent / 'runner.py'
                gate_path = Path(__file__).parents[1] / 'verify-sqlite-temp.py'
                runner.write_text(f"""import importlib.util,os,sys
from pathlib import Path
spec=importlib.util.spec_from_file_location('gate',{str(gate_path)!r})
gate=importlib.util.module_from_spec(spec);spec.loader.exec_module(gate)
gate.os.geteuid=lambda:1000
gate.tempfile.mkdtemp=lambda **kwargs:{str(root)!r}
gate.shutil.disk_usage=lambda path:type('Usage',(),{{'free':20*1024**3}})()
gate.verify_launcher_pins=lambda launcher:None
p=Path({str(root / 'archive')!r});p.write_bytes(b'synthetic')
gate.make_fixture=lambda root:(p,{{}})
def instrument(given_root, archive, manifest):
 assert given_root == p.parent and archive == p and manifest['archive_bytes'] == len(p.read_bytes())
 return {{}}
gate.instrument_disposable=instrument
gate.LOG_TIMEOUT=.05
owned=[]; original=gate.OwnedChild
def child(*args,**kwargs):
 value=original(*args,**kwargs);owned.append(value);return value
gate.OwnedChild=child
sys.argv=['gate','--launcher',{str(launcher)!r},'--image','test.invalid/image@sha256:'+64*'a']
try:
 gate.main()
finally:
 assert len(owned)>=5
 for value in owned:
  assert value.waited and value.process.stdout.closed
  try: os.waitpid(value.process.pid,os.WNOHANG)
  except ChildProcessError: pass
  else: raise AssertionError('command root was not actually reaped')
 Path({str(parent / 'reaped')!r}).write_text(str(len(owned)))
""")
                result = subprocess.run([sys.executable, str(runner)], capture_output=True, timeout=10)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertGreaterEqual(int((parent / 'reaped').read_text()), 5)
                report = json.loads((root / 'evidence/report.json').read_text())
                self.assertEqual(report['status'], 'diagnostic-failed')
                self.assertEqual(report['termination_signal'], signal.Signals(signum).name)
                self.assertEqual(report['disposable_down_exit'], 0)
                self.assertIn('log_capture_error', report)
                self.assertNotIn('export_status', report)
                self.assertEqual(calls.read_text().splitlines()[-2:], ['logs', 'down'])



class HostRecovery(unittest.TestCase):
    @staticmethod
    def gate():
        path = Path(__file__).parents[1] / 'verify-sqlite-temp.py'
        spec = importlib.util.spec_from_file_location('host_recovery_gate', path)
        value = importlib.util.module_from_spec(spec); spec.loader.exec_module(value)
        return value

    def test_barrier_strict_epochs_remaining_deadline_and_stop(self):
        gate = self.gate()
        epoch = 'SQLITE338_CORE {"kind":"runtime-exec","runtime_binary_unchanged":true}\n'
        restart = '[entrypoint] canvas-import restart — relaunching Saturn only\n'
        for mode in ('success', 'missing', 'duplicate', 'malformed', 'changed-runtime',
                     'regressed', 'command-failed', 'stop-before', 'stop-after', 'expired-after'):
            with self.subTest(mode=mode):
                now, calls, stopped = [100.0], [], [mode == 'stop-before']
                output = {'duplicate': epoch * 2 + restart * 2,
                          'malformed': 'SQLITE338_CORE {broken\n',
                          'changed-runtime': epoch.replace('true', 'false')}.get(mode, epoch)
                def run(*command, timeout, deadline):
                    calls.append(command)
                    self.assertEqual(command, ('logs', '--lines', '10000'))
                    self.assertEqual(deadline, 100.6)
                    self.assertLessEqual(timeout, deadline - now[0] + 1e-9)
                    text = output
                    if mode == 'success' and len(calls) > 1: text = epoch * 2 + restart
                    if mode == 'regressed': text = epoch if len(calls) == 1 else ''
                    if mode == 'stop-after': stopped[0] = True
                    if mode == 'expired-after': now[0] = deadline
                    return subprocess.CompletedProcess(command, 1 if mode == 'command-failed' else 0, text, '')
                def pause(seconds): now[0] += seconds
                kwargs = dict(deadline=100.6, stopped=lambda: stopped[0], clock=lambda: now[0], pause=pause)
                if mode == 'success':
                    self.assertEqual(gate.await_host_import_restart(run, **kwargs), {'import_restart_count': 1, 'runtime_execs': 2})
                else:
                    with self.assertRaises((AssertionError, ValueError, TimeoutError)):
                        gate.await_host_import_restart(run, **kwargs)
                if mode == 'stop-before': self.assertEqual(calls, [])
                self.assertLessEqual(len(calls), 4)

    def test_actual_host_path_waits_for_delayed_epoch_and_fails_closed(self):
        epoch = 'SQLITE338_CORE {"kind":"runtime-exec","runtime_binary_unchanged":true}\n'
        restart = '[entrypoint] canvas-import restart — relaunching Saturn only\n'
        for mode in ('success', 'missing', 'duplicate', 'malformed', 'TERM', 'INT'):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as folder:
                parent = Path(folder); root = parent / 'state'; root.mkdir(mode=0o700)
                log = parent / 'epoch'; log.write_text(epoch)
                ready, requests, targets, timers = [], [], [], []
                class ImportServer(BaseHTTPRequestHandler):
                    def log_message(self, *_args): pass
                    def reply(self, status, payload):
                        data = json.dumps(payload).encode()
                        self.send_response(status); self.send_header('Content-Length', str(len(data))); self.end_headers()
                        self.wfile.write(data)
                    def do_POST(self):
                        data = self.rfile.read(int(self.headers.get('Content-Length', '0')))
                        requests.append(self.path)
                        if self.path.endswith('/canvas/import'):
                            self.reply(200, {'status': 'restarting', 'staged_positions': False})
                            def transition():
                                if mode in ('TERM', 'INT'):
                                    sig = signal.SIGTERM if mode == 'TERM' else signal.SIGINT
                                    os.kill(targets[0], sig); os.kill(targets[0], sig)
                                elif mode != 'missing':
                                    text = epoch * 2 + restart
                                    if mode == 'duplicate': text += restart
                                    if mode == 'malformed': text = 'SQLITE338_CORE {broken\n'
                                    log.write_text(text); ready.append(True)
                            timer = threading.Timer(.15, transition); timer.start(); timers.append(timer)
                        else:
                            if '/api/v1/canvas/import' in requests:
                                self.server.post_login_epochs.append(bool(ready))
                            self.reply(204 if self.path.endswith('/operator/session') else 200, {})
                    def do_GET(self):
                        requests.append(self.path)
                        if self.path.endswith('/graph'):
                            self.server.graph_epochs.append(bool(ready))
                            nodes = [{'id': str(__import__('uuid').UUID(int=i+1))} for i in range(32)] if ready else []
                            edges = [{'message_count': 373664 if i == 0 else 0} for i in range(1024)] if ready else []
                            self.reply(200, {'nodes': nodes, 'edges': edges})
                        else:
                            self.reply(418, {'reason': 'controlled stop after graph; not acceptance'})
                server = HTTPServer(('127.0.0.1', 0), ImportServer)
                server.post_login_epochs, server.graph_epochs = [], []
                thread = threading.Thread(target=server.serve_forever); thread.start()
                try:
                    launcher, calls = parent / 'launcher', parent / 'calls'
                    launcher.write_text(f"""#!{sys.executable}
import sys
from pathlib import Path
with open({str(calls)!r},'a') as out: out.write(sys.argv[1]+'\\n')
if sys.argv[1]=='--launcher-version': print('saturn-selfhost 0.2.33')
if sys.argv[1]=='logs': print(Path({str(log)!r}).read_text(),end='')
""")
                    launcher.chmod(0o755)
                    runner = parent / 'runner.py'; gate_path = Path(__file__).parents[1] / 'verify-sqlite-temp.py'
                    runner.write_text(f"""import importlib.util,os,sys,time
from pathlib import Path
spec=importlib.util.spec_from_file_location('gate',{str(gate_path)!r})
gate=importlib.util.module_from_spec(spec);spec.loader.exec_module(gate)
gate.os.geteuid=lambda:1000
gate.tempfile.mkdtemp=lambda **kwargs:{str(root)!r}
gate.shutil.disk_usage=lambda path:type('Usage',(),{{'free':20*1024**3}})()
gate.verify_launcher_pins=lambda launcher:None
p=Path({str(root / 'archive')!r});p.write_bytes(b'synthetic')
gate.make_fixture=lambda root:(p,{{}})
def instrument(given_root, archive, manifest):
 assert given_root == p.parent and archive is None and manifest is None
 return {{}}
gate.instrument_disposable=instrument
gate.operator_token=lambda root,**kwargs:'f'*64
original=gate.Client
class LocalClient(original):
 def __init__(self,origin,**kwargs):super().__init__(origin,connect_port={server.server_port},**kwargs)
 def request_bytes(self,method,path,*args,**kwargs):
  if path=='/api/v1/login' and getattr(self,'import_sent',False):
   assert self.deadline==gate.recovery_cutoff and time.monotonic()<self.deadline
  value=super().request_bytes(method,path,*args,**kwargs)
  if path=='/api/v1/canvas/import': self.import_sent=True
  return value
gate.Client=LocalClient
barrier=gate.await_host_import_restart
def bounded(run,*,deadline,stopped):
 gate.recovery_cutoff=deadline
 return barrier(run,deadline=min(deadline,time.monotonic()+1),stopped=stopped)
gate.await_host_import_restart=bounded
owned=[];child_class=gate.OwnedChild
def child(*args,**kwargs):
 value=child_class(*args,**kwargs);owned.append(value);return value
gate.OwnedChild=child
sys.argv=['gate','--upload-path','host','--launcher',{str(launcher)!r},'--image','test.invalid/image@sha256:'+64*'a']
try: gate.main()
finally:
 for value in owned:
  assert value.waited and value.process.stdout.closed
  try: os.waitpid(value.process.pid,os.WNOHANG)
  except ChildProcessError: pass
  else: raise AssertionError('command root not actually reaped')
 Path({str(parent / 'reaped')!r}).write_text(str(len(owned)))
""")
                    process = subprocess.Popen([sys.executable, str(runner)], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                    targets.append(process.pid)
                    try:
                        out, error = process.communicate(timeout=8)
                        self.assertEqual(process.returncode, 1, error)
                    finally:
                        if process.poll() is None: process.kill()
                        process.wait(timeout=1)
                    report = json.loads((root / 'evidence/report.json').read_text())
                    self.assertGreaterEqual(int((parent / 'reaped').read_text()), 4)
                    self.assertEqual(report['disposable_down_exit'], 0)
                    self.assertEqual(requests.count('/api/v1/canvas/import'), 1)
                    self.assertEqual(calls.read_text().splitlines()[-1], 'down')
                    if mode == 'success':
                        self.assertTrue(server.post_login_epochs and all(server.post_login_epochs))
                        self.assertEqual(server.graph_epochs, [True])
                        self.assertEqual(report['graph_nodes'], 32)
                        self.assertEqual(report['import_restart_count'], 1)
                        self.assertEqual(report['runtime_execs'], 2)
                        self.assertEqual(report['export_status'], 418)
                    else:
                        self.assertEqual(server.post_login_epochs, [])
                        self.assertEqual(server.graph_epochs, [])
                        self.assertNotIn('export_status', report)
                finally:
                    for timer in timers: timer.join(2)
                    server.shutdown(); thread.join(2); server.server_close()


class ComposedOwnerClient(unittest.TestCase):
    def test_actual_full_client_owner_wire_restart_failure_signals_and_cleanup(self):
        for mode in ('success', 'silent', 'TERM', 'INT', 'close-fault'):
            with self.subTest(mode=mode), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                archive = b'z' * 23954310
                m = manifest(archive)
                (root / 'import.json').write_text(json.dumps(m))
                (root / 'synthetic-import.tar.gz').write_bytes(archive)
                for path in root.iterdir():
                    path.chmod(0o444)
                imported, restarted = root / 'imported', root / 'restarted'
                requests, release = [], threading.Event()
                parent = os.getpid()
                class Handler(BaseHTTPRequestHandler):
                    def log_message(self, *_args):
                        pass
                    def do_POST(self):
                        data = self.rfile.read(int(self.headers.get('Content-Length', 0)))
                        requests.append((self.path, bool(data)))
                        assert self.headers['Host'] == '127.0.0.1:49321'
                        status, cookie = 200, None
                        if self.path.endswith('/login'):
                            if imported.exists():
                                until = time.monotonic() + 1
                                while not restarted.exists() and time.monotonic() < until:
                                    time.sleep(.01)
                                assert restarted.exists(), 'actual simulated exit75 not waited'
                            cookie = 'saturn_user=synthetic; Path=/; HttpOnly'
                        elif self.path.endswith('/operator/session'):
                            status = 403 if json.loads(data)['token'] == '0' * 64 else 204
                            cookie = 'saturn_operator=private; Path=/; HttpOnly' if status == 204 else None
                        elif self.path.endswith('/import'):
                            if not data or self.headers['Origin'] != m['origin']:
                                status = 403
                            else:
                                assert hashlib.sha256(data).hexdigest() == m['body_sha256']
                                assert 'saturn_operator=' in self.headers['Cookie']
                                imported.touch()
                                if mode in ('silent', 'TERM', 'INT'):
                                    if mode != 'silent':
                                        os.kill(parent, getattr(signal, 'SIG' + mode))
                                        os.kill(parent, getattr(signal, 'SIG' + mode))
                                    release.wait(2)
                        try:
                            self.send_response(status)
                            if cookie:
                                self.send_header('Set-Cookie', cookie)
                            self.send_header('Content-Length', '2'); self.end_headers(); self.wfile.write(b'{}')
                        except (BrokenPipeError, ConnectionResetError):
                            pass
                server = HTTPServer(('127.0.0.1', 0), Handler)
                thread = threading.Thread(target=server.serve_forever); thread.start()
                # Actual exit75/wait/relaunch, not a claimed client restart marker.
                actor = root / 'actor.py'
                actor.write_text("import pathlib,sys,time\np=pathlib.Path(sys.argv[1]);r=pathlib.Path(sys.argv[2])\nif not r.exists():\n while not p.exists(): time.sleep(.01)\n raise SystemExit(75)\nwhile True: time.sleep(.1)\n")
                shell = root / 'entry.sh'
                shell.write_text(f"trap 'kill \"$pid\" 2>/dev/null; wait \"$pid\"; exit 0' TERM INT\nwhile :; do\n {sys.executable} {actor} {imported} {restarted} & pid=$!\n wait \"$pid\"; code=$?\n if [ \"$code\" = 75 ]; then touch {restarted}; else exit \"$code\"; fi\ndone\n")
                command = [sys.executable, '-c',
                    "import sys,os;from pathlib import Path;sys.path.insert(0,sys.argv[1]);import guest_import as g;"
                    "raise SystemExit(g.main(root=Path(sys.argv[2]),once=Path(sys.argv[2])/'once',port=int(sys.argv[3]),total=float(sys.argv[4]),uid=os.getuid()))",
                    str(Path(__file__).parent), str(root), str(server.server_port), str(.15 if mode == 'silent' else 10)]
                children, fired = [], False
                original_child, original_close = owner.OwnedChild, owner.OwnedChild.close
                def spawn(*args, **kwargs):
                    child = original_child(*args, **kwargs); children.append(child); return child
                def close(child):
                    nonlocal fired
                    code = original_close(child)
                    if mode == 'close-fault' and child is children[-1] and not fired:
                        fired = True
                        raise OSError('synthetic-capture-close')
                    return code
                def hook(where):
                    if where == 'serving':
                        os.kill(os.getpid(), signal.SIGTERM)
                sink = io.StringIO()
                try:
                    with patch.object(owner, 'OwnedChild', side_effect=spawn), patch.object(original_child, 'close', close), redirect_stdout(sink):
                        try:
                            code = owner.supervise(m, ['/bin/sh', str(shell)], command,
                                {'PATH': os.environ['PATH'], 'SATURN_SELFHOST__OPERATOR_TOKEN': 'f' * 64}, limit=10, hook=hook)
                        except OSError:
                            code = 1
                finally:
                    release.set(); server.shutdown(); thread.join(3); server.server_close()
                self.assertFalse(thread.is_alive())
                self.assertTrue(children and all(child.waited for child in children))
                for child in children:
                    with self.assertRaises(ChildProcessError):
                        os.waitpid(child.process.pid, os.WNOHANG)
                records = client.protocol_records(sink.getvalue(), m, complete=mode == 'success')
                self.assertEqual(code, 0 if mode == 'success' else 1)
                self.assertEqual(len([path for path, body in requests if path.endswith('/import') and body]), 1)
                self.assertEqual(len(records['REAP']), 1)
                self.assertEqual(len(records['START']), 1)
                self.assertLessEqual(len(records['PROGRESS']), 34)
                self.assertNotIn('f' * 64, sink.getvalue())
                self.assertNotIn('private', sink.getvalue())
                self.assertIn('post-client-spawn', [row['phase'] for row in records['OWNER']])
                if mode in ('TERM', 'INT', 'silent'):
                    self.assertNotIn('recovery-ready', [row['phase'] for row in records['CLIENT']])
                if mode == 'close-fault':
                    self.assertIn('client-close-failed', [row['phase'] for row in records['OWNER']])
                self.assertFalse(any(row.name == 'sqlite-http-deadline' for row in threading.enumerate()))

    def test_start_before_failed_client_spawn_is_not_spawn_success(self):
        children = []
        original = owner.OwnedChild
        def spawn(command, **kwargs):
            if children:
                raise OSError('synthetic-before-client')
            child = original(command, **kwargs); children.append(child); return child
        sink = io.StringIO()
        with patch.object(owner, 'OwnedChild', side_effect=spawn), redirect_stdout(sink):
            with self.assertRaises(OSError):
                owner.supervise(manifest(), [sys.executable, '-c', 'import time;time.sleep(10)'], ['unused'], {})
        records = client.protocol_records(sink.getvalue(), manifest(), complete=False)
        self.assertEqual(len(records['START']), 1)
        self.assertIn('pre-client-spawn', [row['phase'] for row in records['OWNER']])
        self.assertNotIn('post-client-spawn', [row['phase'] for row in records['OWNER']])
        self.assertFalse(records['REAP'])
        self.assertTrue(children[0].waited)


class ActualOwner(unittest.TestCase):
    def test_success_failure_and_timeout_wait_before_ack_both_children_reaped(self):
        for mode in ('success', 'failure', 'timeout', 'malformed'):
            m = manifest()
            command = [sys.executable, '-c', "import time;time.sleep(10)"]
            payload = result(m, mode != 'failure')
            output = json.dumps(payload) if mode != 'malformed' else 'not-json'
            phases = ''.join(json.dumps({'run_id': m['run_id'], 'phase': phase, 'elapsed_ms': i}) + '\n' for i, phase in enumerate(client.CLIENT_PHASES))
            script = f"import time;print({(phases + output)!r},flush=True);" + ('time.sleep(10)' if mode == 'timeout' else f"raise SystemExit({int(mode == 'failure')})")
            children = []
            original = owner.OwnedChild
            def spawn(*args, **kwargs):
                child = original(*args, **kwargs); children.append(child); return child
            def hook(where):
                if where == 'serving':
                    os.kill(os.getpid(), signal.SIGTERM)
            sink = io.StringIO()
            with patch.object(owner, 'OwnedChild', side_effect=spawn), redirect_stdout(sink):
                try:
                    code = owner.supervise(m, command, [sys.executable, '-c', script], {}, limit=4.1, hook=hook)
                except (ValueError, AssertionError):
                    code = 1
            self.assertEqual(code, 0 if mode == 'success' else 1)
            self.assertEqual(len(children), 2)
            self.assertTrue(all(row.process.returncode is not None for row in children))
            for child in children:
                with self.assertRaises(ChildProcessError):
                    os.waitpid(child.process.pid, os.WNOHANG)
            if mode in ('success', 'failure'):
                records = client.protocol_records(sink.getvalue(), m, complete=False)
                self.assertEqual(records['REAP'][0]['exit'], int(mode == 'failure'))

    def test_real_repeated_signals_before_spawn_wait_and_cleanup_prevent_followup(self):
        for seam in ('before-entry', 'before-client', 'wait', 'cleanup-entry'):
            children, fired = [], False
            original = owner.OwnedChild
            def spawn(*args, **kwargs):
                child = original(*args, **kwargs); children.append(child); return child
            def hook(where):
                nonlocal fired
                if where == seam and not fired:
                    fired = True
                    os.kill(os.getpid(), signal.SIGTERM)
                    os.kill(os.getpid(), signal.SIGINT)
                if where == 'cleanup-entry':
                    os.kill(os.getpid(), signal.SIGTERM)
                    os.kill(os.getpid(), signal.SIGINT)
            with patch.object(owner, 'OwnedChild', side_effect=spawn), redirect_stdout(io.StringIO()):
                owner.supervise(manifest(), [sys.executable, '-c', 'import time;time.sleep(10)'],
                                [sys.executable, '-c', 'import time;time.sleep(10)'], {}, limit=4.1, hook=hook)
            self.assertTrue(fired)
            self.assertTrue(all(row.process.returncode is not None for row in children))
            if seam == 'before-entry':
                self.assertEqual(children, [])
            elif seam == 'before-client':
                self.assertEqual(len(children), 1)

    def test_owner_observation_sink_fault_cannot_skip_either_actual_wait(self):
        m, children = manifest(), []
        original_child, original_emit = owner.OwnedChild, owner.emit
        def spawn(*args, **kwargs):
            child = original_child(*args, **kwargs); children.append(child); return child
        def emit(kind, value):
            if kind == 'OWNER':
                raise OSError('synthetic-broken-observation-sink')
            original_emit(kind, value)
        command = [sys.executable, '-c', "import time;time.sleep(10)"]
        script = f"print({json.dumps(result(m, False))!r},flush=True);raise SystemExit(1)"
        sink = io.StringIO()
        with patch.object(owner, 'OwnedChild', side_effect=spawn), patch.object(owner, 'emit', side_effect=emit), redirect_stdout(sink):
            self.assertEqual(owner.supervise(m, command, [sys.executable, '-c', script], {}, limit=5), 1)
        self.assertTrue(all(child.waited for child in children))
        for child in children:
            with self.assertRaises(ChildProcessError):
                os.waitpid(child.process.pid, os.WNOHANG)
        self.assertFalse(client.protocol_records(sink.getvalue(), m, complete=False)['OWNER'])
        with self.assertRaises(AssertionError):
            client.protocol_records(sink.getvalue(), m)

    def test_actual_partial_capture_setup_failure_reaps_client_and_entry(self):
        children = []
        original = subprocess.Popen
        def spawn(*args, **kwargs):
            child = original(*args, **kwargs)
            children.append(child)
            return child
        with patch.object(owner.subprocess, 'Popen', side_effect=spawn), \
                patch.object(owner.os, 'set_blocking', side_effect=OSError('injected-setup')), \
                redirect_stdout(io.StringIO()):
            with self.assertRaises(OSError):
                owner.supervise(manifest(), [sys.executable, '-c', 'import time;time.sleep(10)'],
                                [sys.executable, '-c', 'import time;time.sleep(10)'], {}, limit=4.1)
        self.assertEqual(len(children), 2)
        self.assertTrue(all(child.returncode is not None for child in children))
        self.assertTrue(children[1].stdout.closed)
        for child in children:
            with self.assertRaises(ChildProcessError):
                os.waitpid(child.pid, os.WNOHANG)

    def test_actual_client_sibling_outside_runtime_trace(self):
        # A traced owned sibling cannot observe the independent client's writes.
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            sibling = root / 'etilqs_client'
            tracer = Path(__file__).with_name('trace_core.py')
            traced = subprocess.Popen([sys.executable, str(tracer), '/bin/true'],
                                      stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            writer = subprocess.Popen([sys.executable, '-c', f"open({str(sibling)!r},'wb').write(b'x'*4096)"],
                                      stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                self.assertEqual(writer.wait(timeout=2), 0)
                log, _ = traced.communicate(timeout=3)
                self.assertEqual(traced.returncode, 0)
                self.assertNotIn(str(sibling), log)
                spec = importlib.util.spec_from_file_location('gate', Path(__file__).parents[1] / 'verify-sqlite-temp.py')
                gate = importlib.util.module_from_spec(spec); spec.loader.exec_module(gate)
                self.assertFalse(gate.runtime_evidence(log)['runtime_temp_file_spill_observed'])
                self.assertEqual(sibling.stat().st_size, 4096)
            finally:
                for child in (traced, writer):
                    if child.poll() is None:
                        child.kill()
                    child.wait(timeout=1)


if __name__ == '__main__':
    unittest.main()
