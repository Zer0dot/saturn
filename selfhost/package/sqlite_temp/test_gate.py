#!/usr/bin/env python3
"""CI headroom policy tests: never start a VM to test validation."""
import contextlib
import importlib.util
import io
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location('sqlite_gate', Path(__file__).resolve().parents[1] / 'verify-sqlite-temp.py')
gate = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(gate)
IMAGE = 'ghcr.io/zer0dot/saturn-tenant@sha256:' + 'a' * 64


class Headroom(unittest.TestCase):
    def test_trace_acceptance_excludes_python_and_retains_every_runtime_failure(self):
        def core(kind):
            return 'SQLITE338_CORE ' + json.dumps({'kind': kind})
        def trace(**record):
            return 'SQLITE338_TRACE ' + json.dumps(record)
        python_write = trace(kind='temp-file-write', path='/tmp/etilqs_python', bytes=4096)
        runtime_write = trace(kind='temp-file-write', path='/data/state/sqlite-tmp/etilqs_runtime', bytes=4096)
        log = '\n'.join([core('identity'), python_write, core('runtime-exec'), runtime_write,
            trace(kind='trace-error', errno=5),
            trace(kind='temp-path-syscall', call='openat', error='EROFS'),
            trace(kind='temp-file-write-error', error='ENOSPC'),
            core('identity'), python_write])
        report = gate.runtime_evidence(log)
        self.assertEqual(len(report['runtime_temp_writes']), 1)
        self.assertEqual(report['runtime_temp_writes'][0]['path'], '/data/state/sqlite-tmp/etilqs_runtime')
        self.assertEqual(report['runtime_trace_errors'][0]['errno'], 5)
        self.assertEqual(report['runtime_temp_open_failures'][0]['error'], 'EROFS')
        self.assertEqual(report['runtime_temp_write_failures'][0]['error'], 'ENOSPC')
        self.assertFalse(gate.runtime_evidence(core('identity') + '\n' + python_write)['runtime_temp_file_spill_observed'])

    def test_proxy_request_privacy_drops_all_metadata_and_unknown_fields(self):
        canaries = ['cookie-canary', 'operator-canary', 'header-canary', 'body-canary', 'path-canary']
        record = {'status': 502, 'duration': .125, 'request': {
            'headers': {'Cookie': [canaries[0]], 'Authorization': [canaries[1]], 'X-Test': [canaries[2]]},
            'body': canaries[3], 'uri': '/' + canaries[4]}, 'error': 'do-not-forward'}
        raw = 'timestamp ERROR caddy ' + json.dumps(record)
        clean = gate.redact(raw)
        self.assertEqual(json.loads(clean.split(' ', 1)[1]),
                         {'reason': 'proxy-error-unknown', 'level': 'error', 'logger': 'unknown',
                          'status': 502, 'duration': .125, 'module': 'unknown', 'line': None})
        self.assertTrue(all(value not in clean for value in canaries))
        malformed = 'caddy {"request": {"Cookie":"cookie-canary", "body":"body-canary"'
        self.assertNotIn('canary', gate.redact(malformed))
        self.assertNotIn('do-not-forward', clean)

    def test_prefixed_proxy_causes_survive_without_request_or_arbitrary_trace(self):
        payload = {'request': {'headers': {'Cookie': ['cookie-canary'], 'Operator': ['operator-canary']},
                               'uri': '/path-canary', 'body': 'body-canary'},
                   'status': 502, 'duration': .001,
                   'err_trace': 'reverseproxy.statusError (reverseproxy.go:1269)', 'err_id': 'id-canary'}
        cases = [('connect: connection refused', 'connection-refused'),
                 ('read tcp 127.0.0.1:3000: i/o timeout', 'upstream-timeout'),
                 ('read: connection timed out', 'upstream-timeout'),
                 ('unknown-upstream-error', 'proxy-error-unknown')]
        for message, reason in cases:
            prefix = '2026/10/18 22:56:23.256\t\x1b[31mERROR\x1b[0m\thttp.log.error\t' + message + '\t'
            clean = gate.redact(prefix + json.dumps(payload))
            value = json.loads(clean.split(' ', 1)[1])
            self.assertEqual((value['reason'], value['level'], value['logger']),
                             (reason, 'error', 'http.log.error'))
            self.assertEqual((value['module'], value['line']), ('reverseproxy.statusError', 1269))
            self.assertNotIn('canary', clean)
        for bad in ('raw-trace-canary', 'reverseproxy.statusError (reverseproxy.go:123456)',
                    'reverseproxy.statusError (reverseproxy.go:1269) cookie-canary'):
            clean = gate.redact(prefix + json.dumps({**payload, 'err_trace': bad}))
            value = json.loads(clean.split(' ', 1)[1])
            self.assertEqual((value['module'], value['line']), ('unknown', None))
            self.assertNotIn('canary', clean)
        for bad in (prefix + '{"request":cookie-canary', prefix + json.dumps(payload) + 'x' * 17000):
            clean = gate.redact(bad)
            self.assertNotIn('canary', clean)
            self.assertEqual(json.loads(clean.split(' ', 1)[1])['module'], 'unknown')

    def test_actual_launcher_file_classification_and_both_pins_fail_closed(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            launcher = root / 'AppRun'; launcher.write_bytes(b'original-apprun')
            native = root / 'usr/bin/saturn-selfhost'; native.parent.mkdir(parents=True)
            native.write_bytes(b'original-native')
            with patch.object(gate, 'LAUNCHER_SHA256', hashlib.sha256(launcher.read_bytes()).hexdigest()), \
                    patch.object(gate, 'NATIVE_SHA256', hashlib.sha256(native.read_bytes()).hexdigest()):
                env = gate.launcher_install_env(launcher)
                self.assertTrue(Path(env['APPIMAGE']).is_file())
                self.assertEqual(Path(env['APPDIR']), root)
                gate.verify_launcher_pins(launcher)
                with self.assertRaises(AssertionError):
                    gate.launcher_install_env(root / 'ExtractAndRun')
                for target in (launcher, native):
                    original = target.read_bytes()
                    target.write_bytes(b'mutated-by-update')
                    with self.assertRaises(AssertionError): gate.verify_launcher_pins(launcher)
                    target.write_bytes(original)
                gate.verify_launcher_pins(launcher)

    def test_invalid_or_insufficient_budget_has_no_effects(self):
        cases = [(['--host-free-gib', '11'], 20), (['--host-free-gib', '12'], 11), ([], 15)]
        for options, free_gib in cases:
            args = ['verify-sqlite-temp.py', '--launcher', sys.executable, '--image', IMAGE, *options]
            with patch.object(sys, 'argv', args), patch.object(gate.os, 'geteuid', return_value=1000), \
                    patch.object(gate.shutil, 'disk_usage', return_value=type('Usage', (), {'free': free_gib * 1024**3})()), \
                    patch.object(gate.tempfile, 'mkdtemp') as mkdir, \
                    patch.object(gate.subprocess, 'run') as process, \
                    contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as result:
                    gate.main()
                self.assertEqual(result.exception.code, 2)
                mkdir.assert_not_called()
                process.assert_not_called()

    def test_real_soft_signals_preserve_bounded_cleanup_and_failure_evidence(self):
        # Real subprocesses/signals, but a harmless fake launcher, not a VM.
        def diagnostic(exit_code, calls, report_path):
            commands = ['--launcher-version', 'update', 'up', 'logs', 'down']
            result = {'exit': exit_code, 'calls': [], 'report': None}
            with contextlib.suppress(Exception):
                for line in calls.read_text().splitlines()[:8]:
                    command = json.loads(line)['command'][0]
                    result['calls'].append(command if command in commands else '<unexpected>')
            with contextlib.suppress(Exception):
                report = json.loads(report_path.read_text())
                log_error = report.get('log_capture_error')
                known_errors = ('launcher-stopped-or-timeout', 'fake-logs-readiness-timeout', None)
                signal = report.get('termination_signal')
                down_exit = report.get('disposable_down_exit')
                result['report'] = {
                    'diagnostic_failed': report.get('status') == 'diagnostic-failed',
                    'signal': signal if signal in ('SIGINT', 'SIGTERM') else None,
                    'down_exit': down_exit if type(down_exit) is int else None,
                    'log_capture_error': log_error if log_error in known_errors else '<unexpected>',
                }
            return result

        for signum, logs_timeout in ((15, False), (2, True)):
            with self.subTest(signum=signum, logs_timeout=logs_timeout), \
                    tempfile.TemporaryDirectory(prefix='sqlite-gate-signal-') as directory:
                parent = Path(directory)
                root = parent / 'disposable'
                root.mkdir()
                calls = parent / 'calls.jsonl'
                logs_ready = parent / 'logs-ready'
                launcher = parent / 'launcher'
                launcher.write_text(f"""#!{sys.executable}
import json, os, signal, sys, time
from pathlib import Path
with open({str(calls)!r}, 'a') as output:
    output.write(json.dumps({{'command': sys.argv[1:], 'home': os.environ['HOME'], 'data': os.environ['SATURN_HOME']}}) + '\\n')
if sys.argv[1] == '--launcher-version':
    print('saturn-selfhost 0.2.33')
elif sys.argv[1] == 'up':
    os.kill(os.getppid(), {signum})
    time.sleep(5)
elif sys.argv[1] == 'logs':
    if {logs_timeout!r}:
        Path({str(logs_ready)!r}).touch()
        time.sleep(5)  # Stay alive past the deadline even on a fast runner.
    else:
        print('synthetic signal cleanup log')
""")
                launcher.chmod(0o755)
                wrapper = parent / 'runner.py'
                wrapper.write_text(f"""import importlib.util, sys, time
from pathlib import Path
spec = importlib.util.spec_from_file_location('gate', {str(SPEC.origin)!r})
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)
gate.os.geteuid = lambda: 1000
gate.tempfile.mkdtemp = lambda **kwargs: {str(root)!r}
gate.shutil.disk_usage = lambda path: type('Usage', (), {{'free': 20 * 1024**3}})()
root = Path({str(root)!r})
(root / 'unused-archive').write_bytes(b'synthetic')
gate.make_fixture = lambda root: (root / 'unused-archive', {{}})
gate.instrument_disposable = lambda *args: {{}}
if {logs_timeout!r}:
    gate.LOG_TIMEOUT = 0.05
    run_owned_launcher = gate.run_owned_launcher
    ready = Path({str(logs_ready)!r})
    def run(launcher, command, env, evidence, **kwargs):
        if command[0] != 'logs':
            return run_owned_launcher(launcher, command, env, evidence, **kwargs)
        # Bound fake-launcher startup separately. The existing timeout and
        # real process cleanup run once the deliberate stall is observable.
        start = time.monotonic()
        ready_at = None
        def clock():
            nonlocal ready_at
            now = time.monotonic()
            if ready_at is None:
                if now - start >= 2:
                    raise RuntimeError('fake-logs-readiness-timeout')
                if ready.is_file():
                    ready_at = now
            return start if ready_at is None else start + (now - ready_at)
        return run_owned_launcher(launcher, command, env, evidence, clock=clock, **kwargs)
    gate.run_owned_launcher = run
gate.LAUNCHER_SHA256 = {hashlib.sha256(launcher.read_bytes()).hexdigest()!r}
gate.NATIVE_SHA256 = gate.LAUNCHER_SHA256
native = Path({str(launcher.parent)!r}) / 'usr/bin/saturn-selfhost'
native.parent.mkdir(parents=True)
native.write_bytes(Path({str(launcher)!r}).read_bytes())
sys.argv = ['verify-sqlite-temp.py', '--launcher', {str(launcher)!r}, '--image', {IMAGE!r}]
gate.main()
""")
                exit_code = None
                report_path = root / 'evidence/report.json'
                try:
                    result = subprocess.run([sys.executable, str(wrapper)], capture_output=True, text=True, timeout=10)
                    exit_code = result.returncode
                    rows = [json.loads(line) for line in calls.read_text().splitlines()]
                    report = json.loads(report_path.read_text())
                    self.assertEqual(exit_code, 1)
                    self.assertEqual([row['command'][0] for row in rows], ['--launcher-version', 'update', 'up', 'logs', 'down'])
                    self.assertTrue(all(row['home'] == str(root / 'home') and row['data'] == str(root / 'data') for row in rows))
                    self.assertEqual(report['status'], 'diagnostic-failed')
                    self.assertEqual(report['termination_signal'], 'SIGTERM' if signum == 15 else 'SIGINT')
                    self.assertEqual(report['disposable_down_exit'], 0)
                    self.assertEqual('log_capture_error' in report, logs_timeout)
                    self.assertTrue((root / 'evidence.tar.gz').is_file())
                    if logs_timeout:
                        self.assertTrue(logs_ready.is_file())
                        self.assertEqual(report['log_capture_error'], 'launcher-stopped-or-timeout')
                    else:
                        self.assertIn('synthetic signal cleanup log', (root / 'evidence/guest.log').read_text())
                except Exception:
                    # Retain only synthetic, allowlisted metadata; diagnostics never mask the original failure.
                    with contextlib.suppress(Exception):
                        print(diagnostic(exit_code, calls, report_path), file=sys.stderr)
                    raise

    def test_explicit_ci_budget_recorded_default_and_guest_guards_unchanged(self):
        with tempfile.TemporaryDirectory(prefix='sqlite-gate-test-') as directory:
            root = Path(directory)
            args = ['verify-sqlite-temp.py', '--launcher', sys.executable, '--image', IMAGE, '--host-free-gib', '12']
            def run(command, **_kwargs):
                self.assertEqual(command[1:], ['--launcher-version'])
                return subprocess.CompletedProcess(command, 0, 'saturn-selfhost 0.2.33\n', '')
            with patch.object(sys, 'argv', args), patch.object(gate.os, 'geteuid', return_value=1000), \
                    patch.object(gate.shutil, 'disk_usage', return_value=type('Usage', (), {'free': 13 * 1024**3})()), \
                    patch.object(gate.tempfile, 'mkdtemp', return_value=str(root)), \
                    patch.object(gate.subprocess, 'check_output', return_value='synthetic-head'), \
                    patch.object(gate.platform, 'platform', return_value='synthetic-host'), \
                    patch.object(gate, 'verify_launcher_pins'), \
                    patch.object(gate, 'OwnedChild') as process, \
                    patch.object(gate, 'make_fixture', side_effect=RuntimeError('stop before fixture/VM')), \
                    contextlib.redirect_stdout(io.StringIO()):
                process.return_value.done.return_value = True
                process.return_value.output = b'saturn-selfhost 0.2.33\n'
                process.return_value.close.return_value = 0
                with self.assertRaises(SystemExit):
                    gate.main()
            self.assertEqual(process.call_count, 1)
            report = json.loads((root / 'evidence/report.json').read_text())
            self.assertEqual(report['host_free_guard_gib'], 12)
            self.assertEqual(gate.HOST_FREE_GIB, 16)
            self.assertEqual(report['disposable_data_size_gib'], 8)
            self.assertEqual(report['agent_root_min_free_bytes'], 2 * 1024**3)
            self.assertNotIn('empty_boot_exit', report)
            self.assertNotIn('disposable_down_exit', report)


if __name__ == '__main__':
    unittest.main()
