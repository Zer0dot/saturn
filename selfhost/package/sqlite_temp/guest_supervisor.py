#!/usr/bin/env python3
"""Disposable harness owner; the HTTP client is never a traced runtime child."""
import json
import os
from pathlib import Path
import signal
import subprocess
import time

from guest_import import ROOT, ClientCapture, load_manifest


class OwnedChild:
    def __init__(self, command, *, env=None, capture=False, cap=8192):
        self.output, self.cap, self.waited = b'', cap, False
        self.process = subprocess.Popen(command, env=env, start_new_session=True,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE if capture else None,
            stderr=subprocess.STDOUT if capture else None)
        try:
            if capture:
                os.set_blocking(self.process.stdout.fileno(), False)
        except BaseException:
            self.close()
            raise

    def done(self):
        return os.waitid(os.P_PID, self.process.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None

    def read(self):
        if self.process.stdout:
            while True:
                try:
                    data = os.read(self.process.stdout.fileno(), 4096)
                except BlockingIOError:
                    break
                if not data:
                    break
                self.output += data
                assert len(self.output) <= self.cap

    def close(self):
        try:
            if self.process.returncode is None:
                try:
                    if not self.done():
                        os.killpg(self.process.pid, signal.SIGTERM)
                        until = time.monotonic() + 1
                        while not self.done() and time.monotonic() < until:
                            time.sleep(.01)
                    try:
                        os.killpg(self.process.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    until = time.monotonic() + 1
                    while True:
                        pid, status = os.waitpid(self.process.pid, os.WNOHANG)
                        if pid:
                            self.process.returncode = os.waitstatus_to_exitcode(status)
                            self.waited = True
                            break
                        if time.monotonic() >= until:
                            raise RuntimeError('owned-reap-timeout')
                        time.sleep(.01)
                finally:
                    self.read()
        finally:
            if self.process.stdout:
                self.process.stdout.close()
        return self.process.returncode


def emit(kind, value):
    print('SQLITE_GATE_' + kind + ' ' + json.dumps(value, separators=(',', ':')), flush=True)


def supervise(manifest, entry_command, client_command, client_env, *, limit=480, hook=lambda _: None):
    stopped = False
    started = time.monotonic()
    def stop(_sig, _frame):
        nonlocal stopped
        stopped = True
    handlers = {sig: signal.signal(sig, stop) for sig in (signal.SIGTERM, signal.SIGINT)}
    entry = client = None
    acknowledged = False
    observed = set()
    def observe(phase):
        if phase not in observed:
            observed.add(phase)
            try:
                emit('OWNER', {'run_id': manifest['run_id'], 'phase': phase,
                               'elapsed_ms': int((time.monotonic() - started) * 1000)})
            except (OSError, ValueError):
                # A broken evidence sink cannot skip owned cleanup. Missing
                # required markers still fail the host acceptance protocol.
                pass
    def close(name, child):
        observe(name + '-close-begin')
        try:
            return child.close()
        except BaseException:
            observe(name + '-close-failed')
            raise
        finally:
            if child.waited:
                observe(name + '-waited')
    capture = ClientCapture(manifest, lambda value: emit('CLIENT', value))
    try:
        hook('before-entry')
        if stopped:
            return 1
        entry = OwnedChild(entry_command)
        hook('before-client')
        if stopped:
            return 1
        emit('START', {'run_id': manifest['run_id']})
        observe('pre-client-spawn')
        try:
            client = OwnedChild(client_command, env={**client_env, 'SQLITE_GATE_RUN_ID': manifest['run_id']}, capture=True)
        except BaseException:
            observe('client-spawn-failed')
            raise
        observe('post-client-spawn')
        observe('poll-entered')
        progress, next_progress = 0, started
        until = started + limit - 4
        while not stopped and not client.done():
            client.read()
            capture.read(client.output)
            if time.monotonic() >= next_progress and progress < 34:
                progress += 1
                emit('PROGRESS', {'run_id': manifest['run_id'], 'ordinal': progress,
                                  'elapsed_ms': int((time.monotonic() - started) * 1000)})
                next_progress = time.monotonic() + 15
            hook('wait')
            if entry.done() or time.monotonic() >= until:
                return 1
            time.sleep(.01)
        if stopped:
            return 1
        client.read()
        code = close('client', client)
        value = capture.read(client.output, final=True)
        assert (code == 0) == (value['status'] == 'pass')
        emit('RESULT', value)
        emit('REAP', {'run_id': manifest['run_id'], 'reaped': True, 'exit': code})
        acknowledged = True
        if code:
            return 1
        while not stopped and not entry.done():
            hook('serving')
            time.sleep(.05)
        return 0 if stopped else 1
    finally:
        try:
            observe('cleanup-begin')
            hook('cleanup-entry')
        finally:
            try:
                if client is not None:
                    try:
                        code = close('client', client)
                        capture.read(client.output)
                    finally:
                        if not acknowledged and client.waited:
                            emit('REAP', {'run_id': manifest['run_id'], 'reaped': True, 'exit': client.process.returncode})
                            acknowledged = True
            finally:
                try:
                    if entry is not None:
                        close('entry', entry)
                finally:
                    for sig, handler in handlers.items():
                        signal.signal(sig, handler)


def main():
    manifest = load_manifest()
    env = {'PATH': '/usr/bin:/bin', 'SATURN_SELFHOST__OPERATOR_TOKEN': os.environ['SATURN_SELFHOST__OPERATOR_TOKEN']}
    return supervise(manifest, ['/usr/local/bin/entrypoint.sqlite-original'],
                     ['/usr/bin/python3', str(ROOT / 'guest_import.py')], env)


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except Exception:
        raise SystemExit(1)
