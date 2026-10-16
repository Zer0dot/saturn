#!/usr/bin/env python3
"""Linux core-only syscall tracer. Logs temp paths and byte counts, never buffers/env/argv."""
import ctypes
import errno
import json
import os
import platform
import signal
import struct
import sys

libc = ctypes.CDLL(None, use_errno=True)
libc.ptrace.restype = ctypes.c_long
libc.ptrace.argtypes = [ctypes.c_uint, ctypes.c_uint, ctypes.c_void_p, ctypes.c_void_p]
SYSCALL, SETOPTIONS, GETINFO = 24, 0x4200, 0x420e
OPTIONS = 1 | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 20)
ARCH = platform.machine()
if ARCH == 'x86_64':
    PATHS = {2: (0, 'open'), 257: (1, 'openat'), 21: (0, 'access'), 269: (1, 'faccessat'),
             439: (1, 'faccessat2'), 4: (0, 'stat'), 262: (1, 'newfstatat'),
             87: (0, 'unlink'), 263: (1, 'unlinkat')}
    WRITES = {1: 'write', 18: 'pwrite64', 20: 'writev'}
elif ARCH == 'aarch64':
    PATHS = {56: (1, 'openat'), 48: (1, 'faccessat'), 439: (1, 'faccessat2'),
             79: (1, 'newfstatat'), 35: (1, 'unlinkat')}
    WRITES = {64: 'write', 68: 'pwrite64', 66: 'writev'}
else:
    raise RuntimeError('unsupported guest trace architecture: ' + ARCH)


def emit(kind, **fields):
    print('SQLITE338_TRACE ' + json.dumps({'kind': kind, **fields}, separators=(',', ':')), flush=True)


def ptrace(request, pid, addr=0, data=0):
    result = libc.ptrace(request, pid, ctypes.c_void_p(addr), ctypes.c_void_p(data))
    if result == -1 and ctypes.get_errno():
        raise OSError(ctypes.get_errno(), os.strerror(ctypes.get_errno()))
    return result


def path_at(pid, address):
    try:
        fd = os.open(f'/proc/{pid}/mem', os.O_RDONLY)
        try:
            return os.pread(fd, 4096, address).split(b'\0', 1)[0].decode(errors='replace')
        finally:
            os.close(fd)
    except OSError:
        return ''


def interesting(path):
    return ('etilqs' in path or path.rstrip('/') in ('/var/tmp', '/usr/tmp', '/tmp')
            or 'sqlite338-probe-' in path)


def main():
    if len(sys.argv) != 2:
        raise RuntimeError('runtime path required')
    child = os.fork()
    if child == 0:
        ptrace(0, 0)
        os.kill(os.getpid(), signal.SIGSTOP)
        os.execv('/usr/bin/python3', ['/usr/bin/python3', os.path.join(os.path.dirname(__file__), 'core_workload.py'), sys.argv[1]])
    def forward(signum, _frame):
        try:
            os.kill(child, signum)
        except ProcessLookupError:
            pass
    signal.signal(signal.SIGTERM, forward)
    signal.signal(signal.SIGINT, forward)
    os.waitpid(child, 0)
    ptrace(SETOPTIONS, child, data=OPTIONS)
    ptrace(SYSCALL, child)
    emit('tracer-start', arch=ARCH, syscall_info='PTRACE_GET_SYSCALL_INFO')
    pending = {}
    bytes_written = 0
    writes = 0
    write_errors = 0
    demonstrated = set()
    status = None
    while True:
        try:
            pid, event = os.waitpid(-1, 0x40000000)
        except ChildProcessError:
            break
        if os.WIFEXITED(event) or os.WIFSIGNALED(event):
            if pid == child:
                status = os.waitstatus_to_exitcode(event)
            continue
        stop = os.WSTOPSIG(event)
        deliver = 0
        if stop == signal.SIGTRAP | 0x80:
            data = ctypes.create_string_buffer(128)
            try:
                ptrace(GETINFO, pid, 128, ctypes.addressof(data))
                operation = data.raw[0]
                if operation == 1:
                    number = struct.unpack_from('Q', data.raw, 24)[0]
                    args = struct.unpack_from('6Q', data.raw, 32)
                    if number in PATHS:
                        index, name = PATHS[number]
                        path = path_at(pid, args[index])
                        if interesting(path):
                            pending[pid] = ('path', name, path, args)
                    elif number in WRITES:
                        try:
                            path = os.readlink(f'/proc/{pid}/fd/{args[0]}')
                        except OSError:
                            path = ''
                        if 'etilqs' in path:
                            pending[pid] = ('write', WRITES[number], path, args)
                elif operation == 2:
                    call = pending.pop(pid, None)
                    if call:
                        result = struct.unpack_from('q', data.raw, 24)[0]
                        kind, name, path, args = call
                        if kind == 'path':
                            flags = args[1] if name == 'open' else args[2] if name == 'openat' else None
                            emit('temp-path-syscall', tid=pid, call=name, path=path, flags=flags,
                                 result=result, error=errno.errorcode.get(-result) if result < 0 else None)
                        elif result < 0:
                            write_errors += 1
                            emit('temp-file-write-error', tid=pid, call=name, path=path, fd=args[0],
                                 result=result, error=errno.errorcode.get(-result))
                        elif result == 0:
                            emit('temp-file-write-zero', tid=pid, call=name, path=path, fd=args[0], result=0)
                        elif result > 0:
                            bytes_written += result
                            writes += 1
                            key = (pid, args[0], path)
                            if key not in demonstrated:
                                demonstrated.add(key)
                                emit('temp-file-write', tid=pid, call=name, path=path, fd=args[0], bytes=result)
            except OSError as error:
                emit('trace-error', errno=error.errno)
                raise
        elif stop not in (signal.SIGTRAP, signal.SIGSTOP):
            deliver = stop
        try:
            ptrace(SYSCALL, pid, data=deliver)
        except OSError as error:
            if error.errno != errno.ESRCH:
                raise
    emit('tracer-exit', child_status=status, temp_write_calls=writes, temp_written_bytes=bytes_written, temp_write_errors=write_errors)
    sys.exit(status if status is not None and status >= 0 else 1)


if __name__ == '__main__':
    main()
