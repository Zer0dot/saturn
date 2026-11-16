#!/usr/bin/env python3
"""Prepare core-only SQLite spill storage before any SQLite process starts.

The managed VM's /data is a persistent ext4 block volume. Do not use /tmp
(tmpfs) or SQLite's /var/tmp fallback (read-only virtiofs despite access(2)).
Other deployments may use a different writable disk filesystem for /data.
"""
import ctypes
import os
from pathlib import Path
import stat
import sys
import uuid

TEMP_NAME = "sqlite-tmp"
MEMORY_FILESYSTEMS = {0x01021994, 0x858458F6, 0x958458F6}  # tmpfs, ramfs, hugetlbfs
DIRECTORY_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC


def filesystem_type(fd):
    # Linux fstatfs starts with a native long f_type on both supported guests.
    libc = ctypes.CDLL(None, use_errno=True)
    buffer = ctypes.create_string_buffer(256)
    if libc.fstatfs(fd, ctypes.byref(buffer)) != 0:
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))
    return ctypes.c_long.from_buffer(buffer).value & 0xFFFFFFFF


def private_child(parent_fd, name, owner_uid):
    try:
        os.mkdir(name, 0o700, dir_fd=parent_fd)
    except FileExistsError:
        pass
    fd = os.open(name, DIRECTORY_FLAGS, dir_fd=parent_fd)
    try:
        info = os.fstat(fd)
        if info.st_uid != owner_uid or stat.S_IMODE(info.st_mode) != 0o700:
            raise RuntimeError("SQLite state/temp directory must be core-owned mode0700")
    except BaseException:
        os.close(fd)
        raise
    return fd


def prepare(data_root=Path("/data"), owner_uid=0):
    """No following/chowning preexisting links; probe only our exclusive file."""
    data_fd = os.open(data_root, DIRECTORY_FLAGS)
    state_fd = temp_fd = probe_fd = None
    probe_name = ".sqlite-probe-" + uuid.uuid4().hex
    created = False
    try:
        state_fd = private_child(data_fd, "state", owner_uid)
        temp_fd = private_child(state_fd, TEMP_NAME, owner_uid)
        if os.fstat(data_fd).st_dev != os.fstat(temp_fd).st_dev:
            raise RuntimeError("SQLite temp storage must stay on the /data volume")
        fs_type = filesystem_type(temp_fd)
        if fs_type in MEMORY_FILESYSTEMS:
            raise RuntimeError("SQLite /data spill storage must not be memory-backed")
        # stat/access/statvfs can report writable even when virtiofs rejects the
        # actual create. Verify the operation SQLite needs, not permission bits.
        probe_fd = os.open(probe_name, os.O_RDWR | os.O_CREAT | os.O_EXCL |
                           os.O_NOFOLLOW | os.O_CLOEXEC, 0o600, dir_fd=temp_fd)
        created = True
        payload = b"sqlite disk spill startup probe\n"
        if os.write(probe_fd, payload) != len(payload):
            raise RuntimeError("short SQLite temp probe write")
        os.fsync(probe_fd)
        os.lseek(probe_fd, 0, os.SEEK_SET)
        if os.read(probe_fd, len(payload)) != payload:
            raise RuntimeError("SQLite temp probe read-back failed")
        return fs_type
    finally:
        if probe_fd is not None:
            os.close(probe_fd)
        try:
            if created:
                os.unlink(probe_name, dir_fd=temp_fd)
        finally:
            for fd in (temp_fd, state_fd, data_fd):
                if fd is not None:
                    os.close(fd)


if __name__ == "__main__":
    try:
        root = Path(sys.argv[1]) if len(sys.argv) > 1 else Path("/data")
        fs_type = prepare(root)
    except (OSError, RuntimeError) as error:
        raise SystemExit(f"[entrypoint] SQLite disk temp storage refused: {error}")
    label = "ext4" if fs_type == 0xEF53 else hex(fs_type)
    print(f"[entrypoint] SQLite temp ready: {root}/state/{TEMP_NAME} mode0700 fs={label}", flush=True)
