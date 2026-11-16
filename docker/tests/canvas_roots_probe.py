#!/usr/bin/env python3
"""Two canvas runtimes on one data volume: each worker sees only its own root."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

SHARES = ('workspace', 'uploads', 'skills')
LAYOUT = (*SHARES, 'state', 'agentroot')


def manifest(root):
    if root == '/data':
        return Path('/run/saturn-agent-ns.pid')
    return Path(f'/run/saturn-agent-ns-{hashlib.sha256(root.encode()).hexdigest()[:12]}.pid')


def worker(record, code, *args):
    result = subprocess.run(
        ['/usr/bin/nsenter', '--target', str(record['pid']), '--user', '--mount', '--pid',
         '--net', f'--root=/proc/{record["pid"]}/root',
         f'--wd=/proc/{record["pid"]}/root', '--setuid=0', '--setgid=0', '--',
         '/usr/bin/env', '-i', 'PATH=/usr/sbin:/usr/bin:/sbin:/bin',
         '/usr/bin/python3', '-c', code, *map(str, args)],
        capture_output=True, text=True, timeout=60)
    if result.returncode:
        raise RuntimeError(f'canvas root probe failed: {result.stdout}\n{result.stderr}')


INSIDE = r'''
import os, pathlib, sys
own, other, token, other_token = sys.argv[1:5]
shares, layout = ('workspace', 'uploads', 'skills'), ('workspace', 'uploads', 'skills', 'state', 'agentroot')
points = [line.split()[4] for line in pathlib.Path('/proc/self/mountinfo').read_text().splitlines()]
for name in shares:
    path = f'{own}/{name}'
    assert path in points, ('own share is not mounted at its host path', path)
    assert pathlib.Path(path, 'canvas-root-probe').read_text() == token, path
for name in layout:
    assert not os.path.lexists(f'{other}/{name}'), ('another canvas root is present', other, name)
    assert not any(p == f'{other}/{name}' or p.startswith(f'{other}/{name}/') for p in points), (other, name)
if not own.startswith(other + '/'):
    assert not os.path.lexists(other), ('another canvas root is present', other)
assert not os.path.lexists(f'{own}/state') and not os.path.lexists(f'{own}/agentroot')
for base, _, files in os.walk('/data'):
    for name in files:
        if name == 'canvas-root-probe':
            assert pathlib.Path(base, name).read_text() != other_token, ('foreign canvas file readable', base)
pathlib.Path(own, 'workspace', 'canvas-root-written').write_text(token)
'''


def main(roots):
    assert os.geteuid() == 0 and len(roots) == 2 and roots[0] != roots[1]
    records = {}
    for root in roots:
        path = manifest(root)
        record = json.loads(path.read_text())
        assert record['version'] == 1 and record['root'] == f'{root}/agentroot/merged', (root, record)
        os.kill(record['pid'], 0)
        assert path.with_suffix('.lock').is_file(), 'each anchor holds its own lock'
        records[root] = record
        for name in SHARES:
            Path(root, name, 'canvas-root-probe').write_text(f'token-{root}')
    one, two = (records[root] for root in roots)
    assert one['pid'] != two['pid'] and manifest(roots[0]) != manifest(roots[1])
    assert os.readlink(f'/proc/{one["pid"]}/ns/mnt') != os.readlink(f'/proc/{two["pid"]}/ns/mnt')
    for own, other in (roots, roots[::-1]):
        worker(records[own], INSIDE, own, other, f'token-{own}', f'token-{other}')
        assert Path(own, 'workspace', 'canvas-root-written').read_text() == f'token-{own}'
        assert not Path(other, 'workspace', 'canvas-root-written').exists() or \
            Path(other, 'workspace', 'canvas-root-written').read_text() == f'token-{other}'
    print('SATURN_CANVAS_ROOTS=PASS ' + ' '.join(roots))


if __name__ == '__main__':
    main(sys.argv[1:])
