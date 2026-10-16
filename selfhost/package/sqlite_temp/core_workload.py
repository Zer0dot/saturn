#!/usr/bin/env python3
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import sys
import tempfile


def emit(kind, **fields):
    print('SQLITE338_CORE ' + json.dumps({'kind': kind, **fields}, separators=(',', ':')), flush=True)


emit('identity', uid=os.getuid(), euid=os.geteuid(), gid=os.getgid(), cwd=os.getcwd(),
     runtime_sha256=hashlib.sha256(Path(sys.argv[1]).read_bytes()).hexdigest(),
     temp_env={key: os.environ.get(key) for key in ('SQLITE_TMPDIR', 'TMPDIR', 'TMP', 'TEMP')})
try:
    mounts = []
    for line in Path('/proc/self/mountinfo').read_text().splitlines():
        before, after = line.split(' - ', 1)
        left, right = before.split(), after.split()
        if left[4] in ('/', '/tmp', '/var/tmp', '/data', '/data/state'):
            mounts.append({'target': left[4], 'options': left[5], 'filesystem': right[0], 'super_options': right[2]})
    emit('temp-mounts', mounts=mounts)
except OSError as error:
    emit('mountinfo-error', errno=error.errno)
for candidate in dict.fromkeys([os.environ.get('SQLITE_TMPDIR'), os.environ.get('TMPDIR'),
                                '/var/tmp', '/usr/tmp', '/tmp', '.']):
    if not candidate:
        continue
    info = {'path': candidate}
    try:
        st = os.stat(candidate)
        info.update(mode=oct(st.st_mode), uid=st.st_uid, gid=st.st_gid,
                    access_write_execute=os.access(candidate, os.W_OK | os.X_OK))
        stat = os.statvfs(candidate)
        info.update(readonly=bool(stat.f_flag & os.ST_RDONLY), free_bytes=stat.f_bavail * stat.f_frsize)
        fd, name = tempfile.mkstemp(prefix='sqlite338-probe-', dir=candidate)
        try:
            os.write(fd, b'synthetic diagnostic\n')
            os.fsync(fd)
            info['actual_create_write_fsync'] = 'ok'
        finally:
            os.close(fd)
            os.unlink(name)
    except OSError as error:
        info.update(errno=error.errno, error=os.strerror(error.errno))
    emit('temp-candidate', **info)
# Probe uses system Python SQLite, NOT the statically-linked runtime SQLite.
try:
    db = sqlite3.connect(':memory:')
    emit('python-sqlite-not-runtime', version=sqlite3.sqlite_version,
         compile_options=[row[0] for row in db.execute('PRAGMA compile_options')],
         default_temp_store=db.execute('PRAGMA temp_store').fetchone()[0])
    db.executescript('PRAGMA temp_store=FILE; PRAGMA temp.cache_size=10; CREATE TEMP TABLE spill (payload BLOB);')
    db.executemany('INSERT INTO spill VALUES (?)', [(b'x' * 32768,)] * 256)
    emit('python-temp-table', rows=db.execute('SELECT COUNT(*) FROM spill').fetchone()[0])
    db.close()
except sqlite3.Error as error:
    emit('python-temp-table-error', code=getattr(error, 'sqlite_errorcode', None), error=str(error))
emit('runtime-exec', runtime_binary_unchanged=True)
os.execv(sys.argv[1], [sys.argv[1]])
