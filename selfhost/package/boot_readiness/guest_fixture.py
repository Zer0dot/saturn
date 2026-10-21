#!/usr/bin/env python3
"""Synthetic restart fixture; staged only under /app in a disposable guest."""
import hashlib
import json
import os
import re
from pathlib import Path
import stat
import signal
import subprocess
import sys
import time

STATE = Path('/data/state/boot-readiness')
ROOT = Path('/data/agentroot')
MANIFEST = Path('/run/saturn-agent-ns.pid')
PHASES = ('normal', 'same-image-restart', 'pending-online', 'pending-offline', 'pending-retry', 'corrupt-cache-restart')
PACKAGES = ('sl', 'hello', 'cowsay')


def emit(record):
    print('BOOT_READINESS_FIXTURE=' + json.dumps(record, separators=(',', ':'), sort_keys=True), flush=True)


def bounded_hash(path):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return None
    try:
        meta = os.fstat(fd)
        if not stat.S_ISREG(meta.st_mode) or meta.st_size > 65536:
            return None
        data = os.read(fd, 65537)
        return hashlib.sha256(data).hexdigest() if len(data) <= 65536 else None
    finally:
        os.close(fd)


def upper_witness(phase):
    marker = STATE / 'upper-witness.json'
    if phase == 'normal':
        marker.write_text('null')
        return None
    upper = ROOT / 'upper'
    assert upper.is_dir() and not upper.is_symlink()
    path = upper / ('.boot-readiness-' + phase)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    try:
        os.write(fd, os.urandom(32))
        owner = upper.stat()
        os.fchown(fd, owner.st_uid, owner.st_gid)
    finally:
        os.close(fd)
    expected = bounded_hash(path)
    assert expected is not None
    marker.write_text(json.dumps({'name': path.name, 'sha256': expected}))
    return expected


def offline_fixture_valid():
    db = ROOT / 'upper/var/lib/dpkg'
    if not (db / 'status').exists():
        db = ROOT / 'base/var/lib/dpkg'
    queried = subprocess.run(['/usr/bin/dpkg-query', '--admindir', str(db), '-W',
                              '-f', '${db:Status-Abbrev}', 'cowsay'],
                             capture_output=True, text=True, timeout=10)
    installed = queried.returncode == 0 and queried.stdout.startswith('ii')
    cached = any(list((ROOT / layer / 'var/cache/apt/archives').glob('cowsay_*.deb'))
                 for layer in ('base', 'upper'))
    return not installed and not cached


def prepare():
    STATE.parent.mkdir(mode=0o700, exist_ok=True)
    STATE.mkdir(mode=0o700, exist_ok=True)
    for directory in (STATE.parent, STATE):
        meta = directory.lstat()
        assert stat.S_ISDIR(meta.st_mode) and meta.st_uid == os.geteuid() and stat.S_IMODE(meta.st_mode) == 0o700
    counter = STATE / 'boot'
    index = int(counter.read_text()) if counter.exists() else 0
    assert 0 <= index < len(PHASES)
    phase = PHASES[index]
    counter.write_text(str(index + 1))
    witness = upper_witness(phase)
    injected = False
    if phase == 'corrupt-cache-restart':
        lists = ROOT / 'upper/var/lib/apt/lists'
        choices = sorted(path for path in lists.iterdir() if path.name.endswith('.lz4')
                         and stat.S_ISREG(path.lstat().st_mode) and path.stat().st_size > 0)
        assert choices
        target = choices[0]
        fd = os.open(target, os.O_WRONLY | os.O_TRUNC | os.O_NOFOLLOW)
        os.close(fd)
        assert target.stat().st_size == 0
        (STATE / 'corrupt-index-name').write_text(target.name)
        injected = True
    offline_valid = offline_fixture_valid() if phase == 'pending-offline' else None
    if phase in ('pending-online', 'pending-offline'):
        assert ROOT.is_dir() and not ROOT.is_symlink()
        (ROOT / 'pending-packages').write_text('hello\n' if phase == 'pending-online' else 'cowsay\n')
        (ROOT / 'pending-packages').chmod(0o600)
    apt = ROOT / 'upper/etc/apt'
    config = apt / 'apt.conf.d/99boot-readiness'
    source = apt / 'boot-readiness.list'
    if phase == 'pending-offline':
        config.parent.mkdir(parents=True, exist_ok=True)
        source.write_text('deb [trusted=yes] http://127.0.0.1:9 noble main universe\n')
        config.write_text('Dir::Etc::sourcelist "boot-readiness.list";\nDir::Etc::sourceparts "-";\n')
        uid, gid = (ROOT / 'upper').stat().st_uid, (ROOT / 'upper').stat().st_gid
        for path in (apt.parent, apt, config.parent, config, source):
            os.chown(path, uid, gid)
        (STATE / 'offline-config.json').write_text(json.dumps({
            'config': bounded_hash(config), 'source': bounded_hash(source)}))
    elif phase == 'pending-retry':
        config.unlink(missing_ok=True)
        source.unlink(missing_ok=True)
    stamp = ROOT / 'base.imageid'
    try:
        runtime = Path('/usr/local/bin/saturn').stat()
        identity = f'/usr/local/bin/saturn:{runtime.st_mtime}:{runtime.st_size}'
    except FileNotFoundError:
        identity = None
    if offline_valid is not None:
        offline_valid = offline_valid and bounded_hash(ROOT / 'pending-packages') == hashlib.sha256(b'cowsay\n').hexdigest()
    stamp_safe = stamp.exists() and stat.S_ISREG(stamp.lstat().st_mode) and stamp.lstat().st_uid == 0
    emit({'phase': phase, 'event': 'prepared', 'base_exists': (ROOT / 'base').is_dir() and not (ROOT / 'base').is_symlink(),
          'base_stamp_safe': stamp_safe, 'upper_witness_sha256': witness, 'corrupt_cache_injected': injected,
          'offline_fixture_valid': offline_valid,
          'base_stamp_sha256': bounded_hash(stamp),
          'image_id_sha256': hashlib.sha256(identity.encode()).hexdigest() if identity is not None else None})


def live_record():
    meta = MANIFEST.lstat()
    assert stat.S_ISREG(meta.st_mode) and meta.st_uid == 0 and stat.S_IMODE(meta.st_mode) == 0o600
    record = json.loads(MANIFEST.read_text())
    assert record['version'] == 1 and record['root'] == '/data/agentroot/merged'
    pid = record['pid']
    assert isinstance(pid, int) and pid > 1
    current = int(Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19])
    assert current == record['start_time']
    for kind in ('user', 'mnt', 'pid', 'net'):
        assert os.readlink(f'/proc/{pid}/ns/{kind}') != os.readlink(f'/proc/self/ns/{kind}')
    return record


def worker(record, script, timeout=120):
    return subprocess.run([
        '/usr/bin/nsenter', '--target', str(record['pid']), '--user', '--mount', '--pid', '--net',
        f'--root=/proc/{record["pid"]}/root', f'--wd=/proc/{record["pid"]}/root',
        '--setuid=0', '--setgid=0', '--', '/usr/bin/env', '-i',
        'PATH=/usr/sbin:/usr/bin:/sbin:/bin', 'HOME=/root', 'DEBIAN_FRONTEND=noninteractive',
        '/usr/bin/python3', '-c', script], capture_output=True, text=True, timeout=timeout)


def snapshot(phase, record):
    result = {'phase': phase, 'event': 'observed', 'readiness_published': True if record is not None else None,
              'pending_exists': (ROOT / 'pending-packages').exists(),
              'base_stamp_sha256': hashlib.sha256((ROOT / 'base.imageid').read_bytes()).hexdigest() if (ROOT / 'base.imageid').exists() else None,
              'isolation_exit': int(Path('/run/boot-readiness-isolation').read_text()) if Path('/run/boot-readiness-isolation').exists() else None,
              'runtime_sha256': hashlib.sha256(Path('/usr/local/bin/saturn').read_bytes()).hexdigest()}
    witness = json.loads((STATE / 'upper-witness.json').read_text())
    result['upper_witness_survived'] = (bounded_hash(ROOT / 'upper' / witness['name']) == witness['sha256']) if witness else None
    before = Path('/run/boot-readiness-pre-probe.json')
    if before.exists():
        result.update(json.loads(before.read_text()))
    frames = Path('/run/boot-readiness-probe-frames.json')
    if frames.exists():
        result.update(json.loads(frames.read_text()))
    attempts = ROOT / 'pending-attempts'
    result['pending_attempts'] = int(attempts.read_text()) if attempts.exists() else 0
    assert 0 <= result['pending_attempts'] <= 100
    if record is not None:
        checked = worker(record, '''import json, pathlib, subprocess
packages = {}
for name in ('sl', 'hello', 'cowsay'):
    p = subprocess.run(['/usr/bin/dpkg-query', '-W', '-f', '${db:Status-Abbrev}', name], capture_output=True, text=True)
    packages[name] = p.returncode == 0 and p.stdout.startswith('ii')
active = 0
for path in pathlib.Path('/proc').glob('[0-9]*/comm'):
    try:
        active += path.read_text().strip() in ('apt-get', 'dpkg')
    except OSError:
        pass
print(json.dumps({'packages': packages, 'active_package_processes': active}))
''')
        assert checked.returncode == 0
        measured = json.loads(checked.stdout)
        assert set(measured) == {'packages', 'active_package_processes'}
        assert set(measured['packages']) == set(PACKAGES)
        assert all(type(value) is bool for value in measured['packages'].values())
        assert type(measured['active_package_processes']) is int
        result.update(measured)
        if phase == 'pending-offline':
            expected = json.loads((STATE / 'offline-config.json').read_text())
            effective = worker(record, '''import hashlib, json, pathlib, subprocess
paths = ('/etc/apt/apt.conf.d/99boot-readiness', '/etc/apt/boot-readiness.list')
hashes = []
for path in paths:
    p = pathlib.Path(path)
    hashes.append(hashlib.sha256(p.read_bytes()).hexdigest() if p.is_file() else None)
query = subprocess.run(['/usr/bin/apt-config', 'shell', 'SOURCE', 'Dir::Etc::sourcelist', 'PARTS', 'Dir::Etc::sourceparts'], capture_output=True, text=True, check=True)
print(json.dumps({'hashes': hashes, 'effective': query.stdout.splitlines() == ["SOURCE='boot-readiness.list'", "PARTS='-'"]}))
''')
            assert effective.returncode == 0
            effective = json.loads(effective.stdout)
            result['offline_source_effective'] = (effective['effective'] and effective['hashes'] == [expected['config'], expected['source']]
                and bounded_hash(ROOT / 'upper/etc/apt/apt.conf.d/99boot-readiness') == expected['config']
                and bounded_hash(ROOT / 'upper/etc/apt/boot-readiness.list') == expected['source'])
    emit(result)


def current_phase():
    return PHASES[int((STATE / 'boot').read_text()) - 1]


def apt_metadata(record):
    try:
        result = worker(record, '''import json, pathlib, stat, subprocess, time
root = pathlib.Path('/var/lib/apt/lists')
paths = sorted(p for p in root.iterdir() if p.name not in ('lock', 'partial', 'auxfiles'))
complete = len(paths) <= 64 and all(stat.S_ISREG(p.lstat().st_mode) for p in paths[:64])
zero = any(p.stat().st_size == 0 for p in paths[:64] if p.is_file())
zero_lz4 = any(p.suffix == '.lz4' and p.stat().st_size == 0 for p in paths[:64] if p.is_file())
valid = complete
compressed = [p for p in paths[:64] if p.suffix == '.lz4']
deadline = time.monotonic() + 30
for p in compressed:
    try:
        checked = subprocess.run(['/usr/lib/apt/apt-helper', 'cat-file', str(p)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=max(0.01, min(10, deadline - time.monotonic())))
        valid = valid and p.stat().st_size > 0 and checked.returncode == 0
    except subprocess.TimeoutExpired:
        valid = complete = False
        break
print(json.dumps({'apt_lists_known': True, 'apt_lists_present': bool(paths), 'apt_lists_zero_size': zero,
                  'apt_lists_lz4_present': bool(compressed), 'apt_lists_lz4_valid': valid, 'apt_lists_scan_complete': complete, 'apt_lists_zero_lz4': zero_lz4}))
''', timeout=45)
    except subprocess.TimeoutExpired:
        result = None
    fields = ('apt_lists_known', 'apt_lists_present', 'apt_lists_zero_size', 'apt_lists_lz4_present',
              'apt_lists_lz4_valid', 'apt_lists_scan_complete', 'apt_lists_zero_lz4')
    if result is None or result.returncode:
        return dict.fromkeys(fields, False)
    observed = json.loads(result.stdout)
    assert set(observed) == set(fields) and all(type(value) is bool for value in observed.values())
    return observed


def probe_frames(text):
    frames = {}
    for key, pattern in [('isolation_probe_line', r'File "/app/boot-readiness/isolation-probe.py", line ([0-9]+)'),
                         ('isolation_worker_line', r'File "<string>", line ([0-9]+)')]:
        lines = re.findall(pattern, text)
        frames[key] = min(10000, int(lines[-1])) if lines else 0
    frames['isolation_failure_kind'] = ('timeout' if 'subprocess.TimeoutExpired:' in text else
        'subprocess-exit' if 'subprocess.CalledProcessError:' in text else
        'assertion' if 'AssertionError' in text else 'other' if text else 'none')
    codes = re.findall(r'returned non-zero exit status ([0-9]+)', text)
    frames['isolation_subprocess_exit'] = min(255, int(codes[-1])) if codes else 0
    categories = [('permission', ('Permission denied', 'Operation not permitted')),
                  ('read-only', ('Read-only file system',)), ('space', ('No space left on device',)),
                  ('locking', ('Could not get lock', 'Unable to acquire')),
                  ('signature', ('NO_PUBKEY', 'not signed', 'Clearsigned file')),
                  ('metadata', ('Hash Sum mismatch', 'Problem parsing', 'Encountered a section', 'MergeList', 'LZ4F:')),
                  ('dns', ('resolve',)), ('network', ('Connection failed', 'Connection refused', 'Could not connect', 'Failed to fetch'))]
    frames['isolation_apt_error'] = next((category for category, needles in categories if any(needle in text for needle in needles)), 'other' if text else 'none')
    subtypes = [('hash-sum', 'Hash Sum mismatch'), ('lz4', 'LZ4F:'), ('parse', 'Problem parsing'), ('merge-list', 'MergeList'), ('section', 'Encountered a section')]
    frames['isolation_apt_metadata_kind'] = next((kind for kind, token in subtypes if token in text), 'none')
    return frames


def probe():
    before = apt_metadata(live_record())
    if current_phase() == 'corrupt-cache-restart':
        name = (STATE / 'corrupt-index-name').read_text()
        assert Path(name).name == name and name.endswith('.lz4')
        checked = worker(live_record(), 'import os; print(int(not os.path.lexists(' + repr('/var/lib/apt/lists/' + name) + ')))')
        before['corrupt_cache_repaired'] = checked.returncode == 0 and checked.stdout.strip() == '1'

    before['copied_probe_sha256'] = hashlib.sha256(Path('/app/boot-readiness/isolation-probe.py').read_bytes()).hexdigest()
    Path('/run/boot-readiness-pre-probe.json').write_text(json.dumps(before))
    result = subprocess.run(['/usr/bin/python3', '/app/boot-readiness/isolation-probe.py'],
                            timeout=240, capture_output=True, text=True)
    if result.returncode == 0 and 'SATURN_ISOLATION_PROBE=PASS' in result.stdout.splitlines():
        print('SATURN_ISOLATION_PROBE=PASS', flush=True)
    frames = probe_frames(result.stderr)
    frames.update({'after_' + key: value for key, value in apt_metadata(live_record()).items()})
    Path('/run/boot-readiness-probe-frames.json').write_text(json.dumps(frames))
    Path('/run/boot-readiness-isolation').write_text(str(result.returncode))
    snapshot(current_phase(), live_record())
    return result.returncode


def run():
    prepare()
    child = subprocess.Popen(['/app/boot-readiness/entrypoint.sh'])
    def stop(number, _frame):
        child.send_signal(number)
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    code = child.wait()
    if not Path('/run/boot-readiness-isolation').exists():
        snapshot(current_phase(), None)
    return code if code >= 0 else 128 - code


if __name__ == '__main__':
    try:
        sys.exit({'run': run, 'probe': probe}[sys.argv[1]]())
    except Exception:
        emit({'event': 'fixture-failed'})
        sys.exit(1)
