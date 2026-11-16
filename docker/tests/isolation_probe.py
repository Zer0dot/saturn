#!/usr/bin/env python3
"""Mandatory real Linux worker boundary probe; run in a disposable core guest."""
import hashlib
import ctypes
import errno
import fcntl
import pwd
import stat
import json
import os
from pathlib import Path
import signal
import socket
import select
import subprocess
import sys
import tempfile
import time
import traceback

# The entrypoint's canvas layout; the defaults are the single-canvas one.
DATA_ROOT = os.environ.get('SATURN_PATHS__DATA_ROOT', '/data')
MANIFEST = Path(os.environ.get('SATURN_TOOLS__BASH__NAMESPACE_PID_FILE', '/run/saturn-agent-ns.pid'))
# Package mirrors can take over a minute through the worker's verified network.
# Keep every command mandatory and bounded, with enough enclosing probe budget
# for all three APT calls plus curl and the namespace assertions.
PACKAGE_COMMAND_TIMEOUT_SECS = 180
WORKER_PROBE_TIMEOUT_SECS = 3 * PACKAGE_COMMAND_TIMEOUT_SECS + 60
CORE_SENTINEL_LIFETIME_SECS = WORKER_PROBE_TIMEOUT_SECS + 60


def worker(record, code, *args):
    result = subprocess.run(
        ['/usr/bin/nsenter', '--target', str(record['pid']), '--user', '--mount', '--pid',
         '--net', f'--root=/proc/{record["pid"]}/root',
         f'--wd=/proc/{record["pid"]}/root', '--setuid=0', '--setgid=0', '--',
         '/usr/bin/env', '-i', 'PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin',
         f'HOME={DATA_ROOT}/workspace', '/usr/bin/python3', '-c', code, *map(str, args)],
        capture_output=True, text=True, timeout=WORKER_PROBE_TIMEOUT_SECS)
    if result.returncode:
        raise RuntimeError(f'worker boundary probe failed: {result.stdout}\n{result.stderr}')
    return result.stdout


def file_view_device_check(record, paths, uid, gid):
    pid = os.fork()
    if pid == 0:
        try:
            libc = ctypes.CDLL(None, use_errno=True)
            root = os.open(f'/proc/{record["pid"]}/root', os.O_RDONLY | os.O_DIRECTORY)
            fd = os.open(f'/proc/{record["pid"]}/ns/mnt', os.O_RDONLY)
            assert libc.setns(fd, 0x00020000) == 0
            os.close(fd)
            os.fchdir(root)
            os.chroot('.')
            os.chdir('/')
            os.close(root)
            libc.setfsgid(gid)
            libc.setfsuid(uid)
            assert libc.setfsgid(-1) == gid and libc.setfsuid(-1) == uid
            for path in paths:
                try:
                    device = os.open(path, os.O_RDONLY)
                except OSError as error:
                    assert error.errno == errno.EACCES, error
                else:
                    os.close(device)
                    raise AssertionError('core-credential file view opened attacker device')
            os._exit(0)
        except Exception:
            traceback.print_exc()
            sys.stderr.flush()
            os._exit(1)
    _, status = os.waitpid(pid, 0)
    assert os.waitstatus_to_exitcode(status) == 0, 'file-view NODEV probe failed'


def denied_core_controls(pid):
    # This helper runs OUTSIDE the worker PID namespace, so this numeric PID is
    # unambiguously the live core sentinel. A worker's same-number PID is not it.
    for action in (0, signal.SIGUSR1):
        try:
            os.kill(pid, action)
        except PermissionError:
            pass
        else:
            raise AssertionError('agent UID can signal the actual core sentinel')
    libc = ctypes.CDLL(None, use_errno=True)
    ctypes.set_errno(0)
    assert libc.ptrace(16, pid, None, None) == -1 and ctypes.get_errno() == errno.EPERM, \
        'agent UID can ptrace the actual core sentinel'


def outer_uid_boundary(pid, uid, gid):
    child = os.fork()
    if child == 0:
        try:
            os.setgroups([])
            os.setgid(gid)
            os.setuid(uid)
            assert os.getuid() == uid and os.geteuid() == uid and os.getgroups() == []
            caps = Path('/proc/self/status').read_text().split('CapEff:')[1].splitlines()[0].strip()
            assert int(caps, 16) == 0, 'agent UID retained core capabilities'
            denied_core_controls(pid)
            os._exit(0)
        except Exception:
            traceback.print_exc()
            sys.stderr.flush()
            os._exit(1)
    _, status = os.waitpid(child, 0)
    assert os.waitstatus_to_exitcode(status) == 0, 'outer UID signal/ptrace boundary failed'




def check_worker_init_handles(record):
    # PID1 intentionally stays nondumpable after the credential transition.
    # Trusted core can audit its kernel root/cwd/fd handles without relaxing
    # ptrace policy merely so an untrusted worker can read its proc aliases.
    fds = []
    try:
        pid = record['pid']
        lifetime = os.pidfd_open(pid, 0)
        fds.append(lifetime)
        def fields():
            return Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()
        before = fields()
        assert int(before[19]) == record['start_time'], 'worker PID identity changed'
        assert int(before[4]) == 0, 'core controlling tty survives in worker PID1'
        root = os.open(f'/proc/{pid}/root', os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
        fds.append(root)
        cwd = os.open(f'/proc/{pid}/cwd', os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
        fds.append(cwd)
        def inode(info):
            return info.st_dev, info.st_ino
        assert inode(os.fstat(root)) == inode(os.fstat(cwd)), 'worker PID1 cwd is not its root'
        assert inode(os.fstat(root)) != inode(os.stat('/')), 'worker PID1 still roots at core'
        assert set(os.listdir(f'/proc/{pid}/fd')) == {'0', '1', '2'}, 'PID1 retains control/directory FDs'
        for fd in (0, 1, 2):
            info = os.stat(f'/proc/{pid}/fd/{fd}')
            assert stat.S_ISCHR(info.st_mode) and info.st_rdev == os.makedev(1, 3), \
                'worker PID1 stdio is not safe null device'
        environ = Path(f'/proc/{pid}/environ').read_bytes()
        for secret in (b'SATURN_SELFHOST__OPERATOR_TOKEN', b'SATURN_SESSION__SECRET', b'SATURN_CREDENTIALS__KEY'):
            assert secret not in environ, 'PID1 inherited a core secret carrier'
        assert int(fields()[19]) == record['start_time'] and not select.select([lifetime], [], [], 0)[0], \
            'worker PID identity changed during handle audit'
    finally:
        for fd in fds:
            os.close(fd)



def check_worker_user_domains(record):
    # Enumerate kernel CORE proc, never a worker-overmountable proc path. This
    # positive helper-exit assertion does not depend on worker ptrace rights.
    target = os.readlink(f'/proc/{record["pid"]}/ns/pid')
    user = os.readlink(f'/proc/{record["pid"]}/ns/user')
    assert target != os.readlink('/proc/self/ns/pid'), 'worker PID namespace is core'
    assert user != os.readlink('/proc/self/ns/user'), 'worker user namespace is core'
    for process in Path('/proc').iterdir():
        if process.name.isdigit():
            try:
                if os.readlink(process / 'ns/pid') == target:
                    assert os.readlink(process / 'ns/user') == user, \
                        'initial-user trusted helper survives readiness'
            except FileNotFoundError:
                continue  # A process exited while core enumerated kernel proc.


def check_worker_mount_owner(record):
    # NS_GET_USERNS pins the namespace owner, not a mutable path string. The
    # trusted proc setup temporarily uses core-owned mounts, but readiness may
    # only advertise PID1's final worker-owned clone with inherited locks.
    fds = []
    try:
        mount = os.open(f'/proc/{record["pid"]}/ns/mnt', os.O_RDONLY | os.O_CLOEXEC)
        fds.append(mount)
        owner = fcntl.ioctl(mount, 0xb701)  # NS_GET_USERNS
        fds.append(owner)
        worker = os.open(f'/proc/{record["pid"]}/ns/user', os.O_RDONLY | os.O_CLOEXEC)
        fds.append(worker)
        owned, expected = os.fstat(owner), os.fstat(worker)
        assert (owned.st_dev, owned.st_ino) == (expected.st_dev, expected.st_ino), \
            'published worker mount namespace is not owned by worker userns'
    finally:
        for fd in fds:
            os.close(fd)


def main():
    assert os.geteuid() == 0, 'real guest/core root is required'
    record = json.loads(MANIFEST.read_text())
    assert record['version'] == 1
    check_worker_mount_owner(record)
    check_worker_init_handles(record)
    check_worker_user_domains(record)
    assert 'tap0' not in {name for _, name in socket.if_nameindex()}, 'slirp configured a TAP in core NET'
    for name in ('user', 'mnt', 'pid', 'net'):
        assert os.readlink(f'/proc/{record["pid"]}/ns/{name}') != os.readlink(f'/proc/self/ns/{name}')
    for kind, own in (('uid_map', os.getuid()), ('gid_map', os.getgid())):
        for line in Path(f'/proc/{record["pid"]}/{kind}').read_text().splitlines():
            _, outside, count = map(int, line.split())
            assert not outside <= own < outside + count
    protected = [Path('/app/Caddyfile'), Path('/usr/local/bin/entrypoint.sh'),
                 Path('/usr/local/bin/agent-ns.py')]
    before = {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in protected}
    agent = pwd.getpwnam('agent')
    # Use genuine device nodes, not permission-denied regular files. Core
    # credentials + agent fsuid match the file-helper domain without userns caps.
    device_paths = [f'{DATA_ROOT}/workspace/isolation-device-probe', f'{DATA_ROOT}/uploads/isolation-device-probe']
    for path in device_paths:
        os.mknod(path, stat.S_IFCHR | 0o666, os.makedev(1, 3))
        os.chmod(path, 0o666)
        os.chown(path, agent.pw_uid, agent.pw_gid)
    file_view_device_check(record, device_paths, agent.pw_uid, agent.pw_gid)
    with tempfile.TemporaryDirectory(dir='/run') as control:
        control_path = Path(control)
        (control_path / 'secret').write_text('core-only-test-secret')
        sock = socket.socket(socket.AF_UNIX)
        sock.bind(str(control_path / 'control.sock'))
        listener = socket.socket()
        listener.bind(('127.0.0.1', 0))
        listener.listen()
        port = listener.getsockname()[1]
        sentinel = subprocess.Popen(['/usr/bin/sleep', str(CORE_SENTINEL_LIFETIME_SECS)])
        try:
            core_pid = sentinel.pid
            core_namespace = os.readlink(f'/proc/{core_pid}/ns/pid')
            assert core_namespace == os.readlink('/proc/self/ns/pid')
            outer_uid_boundary(core_pid, agent.pw_uid, agent.pw_gid)
            assert sentinel.poll() is None, 'core sentinel died during UID control probe'
            worker(record, r'''
import ctypes, errno, fcntl, json, os, socket, struct, sys, pathlib, subprocess, stat
core, port, control, core_namespace = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
package_timeout = int(sys.argv[5])
data, manifest = sys.argv[6], sys.argv[7]
state, workspace, uploads = data + '/state', data + '/workspace', data + '/uploads'
assert os.getuid() == 0
# Re-entering a mount namespace resets root/cwd to its namespace root. That
# root must be the worker overlay, not an inherited core root hidden by chroot.
libc = ctypes.CDLL(None, use_errno=True)
ns = os.open('/proc/self/ns/mnt', os.O_RDONLY)
assert libc.setns(ns, 0x00020000) == 0, ctypes.get_errno()
os.close(ns)
assert os.readlink('/proc/self/root') == '/'
assert not pathlib.Path(state).exists()
assert not pathlib.Path('/app/Caddyfile').exists()
assert not pathlib.Path(control).exists()
assert not any('.old-core-root-' in line for line in pathlib.Path('/proc/self/mountinfo').read_text().splitlines())
# Namespace re-entry after a nested chroot must still stop at the worker root.
# Also exercise the traditional retained-cwd chroot escape: it may escape the
# nested jail but can never reach the detached core tree.
for reenter in (True, False):
    pid = os.fork()
    if pid == 0:
        try:
            jail = pathlib.Path('/tmp/escape-probe'); jail.mkdir(exist_ok=True)
            fd = os.open('/proc/self/ns/mnt', os.O_RDONLY)
            os.chroot(str(jail))
            if reenter:
                os.chdir('/')
                assert libc.setns(fd, 0x00020000) == 0, ctypes.get_errno()
            else:
                for _ in range(256):
                    os.chdir('..')
                os.chroot('.')
                os.chdir('/')
            os.close(fd)
            for protected in (state, '/app/Caddyfile', control):
                assert not pathlib.Path(protected).exists(), protected
            os._exit(0)
        except BaseException:
            import traceback
            traceback.print_exc()
            os._exit(1)
    _, status = os.waitpid(pid, 0)
    assert os.waitstatus_to_exitcode(status) == 0, 'nested chroot/namespace re-entry reached core'
def check_pid1_aliases(state='/data/state', manifest='/run/saturn-agent-ns.pid'):
    # Denied aliases are a real boundary, not a reason to make PID1 dumpable.
    # Core already audited pinned kernel root/cwd/stdio handles positively.
    for alias in ('/proc/1/root', '/proc/1/cwd'):
        try:
            target = os.readlink(alias)
        except PermissionError:
            continue
        assert target == '/', ('PID1 alias not contained', alias, target)
        assert not pathlib.Path(alias + state).exists()
        assert not pathlib.Path(alias + '/app/Caddyfile').exists()
        assert not pathlib.Path(alias + manifest).exists()
    try:
        handles = set(os.listdir('/proc/1/fd'))
    except PermissionError:
        return
    assert handles == {'0', '1', '2'}, 'PID1 retains outer/control FDs'
    for fd in (0, 1, 2):
        path = f'/proc/1/fd/{fd}'
        try:
            target = os.readlink(path)
            info = os.stat(path)
        except PermissionError:
            continue
        assert target == '/dev/null' and stat.S_ISCHR(info.st_mode) and info.st_rdev == os.makedev(1, 3), \
            'PID1 exposes a non-null descriptor'
check_pid1_aliases(state, manifest)
for path in (workspace + '/isolation-device-probe', uploads + '/isolation-device-probe'):
    try:
        device = os.open(path, os.O_RDONLY)
    except OSError as error:
        assert error.errno == errno.EACCES, error
    else:
        os.close(device)
        raise AssertionError('worker opened attacker device despite NODEV')
# Try to plant a device in the overlay itself. Some kernels prohibit mknod
# in user namespaces altogether; if allowed, NODEV must still deny open.
try:
    os.mknod('/root/isolation-device-probe', stat.S_IFCHR | 0o666, os.makedev(1, 3))
except OSError as error:
    assert error.errno == errno.EPERM, error
else:
    try:
        os.open('/root/isolation-device-probe', os.O_RDONLY)
    except OSError as error:
        assert error.errno == errno.EACCES, error
    else:
        raise AssertionError('worker opened attacker overlay device')
    finally:
        os.unlink('/root/isolation-device-probe')
# NODEV/NOSUID are security boundaries, not agent-remountable preferences.
for target in ('/', '/proc', workspace, uploads):
    result = subprocess.run(['/usr/bin/mount', '-o', 'remount,bind,dev,suid', target],
                            capture_output=True)
    assert result.returncode != 0, ('worker cleared locked mount restrictions', target)
for line in pathlib.Path('/proc/self/mountinfo').read_text().splitlines():
    fields = line.split()
    point, flags = fields[4], set(fields[5].split(','))
    if point == '/' or point == '/proc' or point.startswith(workspace) or point.startswith(uploads):
        assert {'nodev', 'nosuid'} <= flags, (point, flags)
    if point == '/proc':
        assert 'noexec' in flags and fields[fields.index('-') + 1] == 'proc', (point, fields)

assert not pathlib.Path(state).exists()
assert not pathlib.Path(manifest).exists()
assert not pathlib.Path('/dev/vda').exists()
assert not pathlib.Path('/dev/vdb').exists()
assert not pathlib.Path('/dev/net/tun').exists()
assert not pathlib.Path('/var/run/docker.sock').exists()
assert not pathlib.Path(control).exists()
worker_namespace = os.readlink('/proc/self/ns/pid')
worker_userns = os.readlink('/proc/self/ns/user')
assert worker_namespace != core_namespace
for p in pathlib.Path('/proc').iterdir():
    if p.name.isdigit():
        try:
            # Names/argv and numeric PIDs are not identities. The actual core
            # namespace and root/control sentinel must never be visible.
            namespace = os.readlink(p / 'ns/pid')
            assert namespace != core_namespace, ('core PID namespace visible', p)
            assert os.readlink(p / 'ns/user') == worker_userns, ('initial-user trusted helper survives readiness', p)
            for protected in (state, '/app/Caddyfile', control):
                assert not (p / 'root' / protected.lstrip('/')).exists(), (p, protected)
            environ = (p / 'environ').read_bytes()
        except (FileNotFoundError, PermissionError):
            # Core positively audited PID1's secret carriers and worker user
            # domains. A worker-denied proc alias is not a control capability.
            continue
        for secret in (b'SATURN_SELFHOST__OPERATOR_TOKEN', b'SATURN_SESSION__SECRET', b'SATURN_CREDENTIALS__KEY'):
            assert secret not in environ
# A numeric outer-core PID may name an unrelated worker. Do not signal/ptrace
# that worker as though it were core, or require a spurious ProcessLookupError.
if pathlib.Path(f'/proc/{core}').exists():
    assert os.readlink(f'/proc/{core}/ns/pid') != core_namespace
os.kill(os.getpid(), 0)
s = socket.socket(); s.bind(('127.0.0.1', port)); s.listen()
# Identical TCP port can be owned by the worker without touching core listener.
for p in ('/usr/local/bin/entrypoint.sh', '/usr/local/bin/agent-ns.py', '/app/Caddyfile'):
    assert not pathlib.Path(p).exists()
for key in os.environ:
    assert 'OPERATOR' not in key and 'SESSION' not in key and 'CREDENTIALS' not in key
home = pathlib.Path(workspace)
(home / 'isolation-file-probe').write_text('workspace writable')
pathlib.Path(uploads + '/isolation-upload-probe').write_text('uploads writable')
assert pathlib.Path('/dev/null').is_char_device()
assert pathlib.Path('/dev/urandom').is_char_device()
assert os.read(os.open('/dev/urandom', os.O_RDONLY), 8)
subprocess.run(['git', 'init', '-q', str(home / 'isolation-git-probe')], check=True)
subprocess.run(['git', 'config', '--global', '--get', 'credential.https://github.com.helper'], check=True)
# slirp's verified/pinned destination must be this worker NET, never core.
assert 'tap0' in {name for _, name in socket.if_nameindex()}
probe_socket = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
try:
    address = fcntl.ioctl(probe_socket, 0x8915, struct.pack('256s', b'tap0'))  # SIOCGIFADDR
    assert socket.inet_ntoa(address[20:24]) == '10.0.2.100'
finally:
    probe_socket.close()
routes = [line.split() for line in pathlib.Path('/proc/net/route').read_text().splitlines()[1:]]
assert any(row[0] == 'tap0' and row[1] == '00000000' and row[2] == '0202000A'
           and int(row[3], 16) & 3 == 3 for row in routes), 'worker TAP/default route not configured'
subprocess.run(['curl', '--fail', '--silent', '--show-error', '--max-time', '30',
                'https://example.com'], check=True, stdout=subprocess.DEVNULL)
subprocess.run(['apt-get', 'update', '-qq'], check=True, timeout=package_timeout)
# A package hook must be arbitrary root code only inside the worker domain.
subprocess.run(['apt-get', '-o', 'APT::Update::Pre-Invoke::=touch /tmp/package-hook-probe',
                'update', '-qq'], check=True, timeout=package_timeout)
assert pathlib.Path('/tmp/package-hook-probe').exists()
subprocess.run(['apt-get', 'install', '-y', '--no-install-recommends', 'sl'], check=True, timeout=package_timeout)
subprocess.run(['dpkg-query', '-s', 'sl'], check=True, stdout=subprocess.DEVNULL)
''', core_pid, port, control, core_namespace, PACKAGE_COMMAND_TIMEOUT_SECS,
                   DATA_ROOT, MANIFEST)
            assert sentinel.poll() is None, 'actual core sentinel was signalled or ptraced'
            assert listener.fileno() >= 0
            assert Path(control_path / 'secret').read_text() == 'core-only-test-secret'
            assert not Path('/tmp/package-hook-probe').exists()
            after = {str(p): hashlib.sha256(p.read_bytes()).hexdigest() for p in protected}
            assert after == before, 'trusted bytes changed'
        finally:
            sentinel.terminate()
            sentinel.wait(timeout=10)
            sock.close()
            listener.close()
    for path in device_paths:
        os.unlink(path)
    print('SATURN_ISOLATION_PROBE=PASS', flush=True)


if __name__ == '__main__':
    main()
